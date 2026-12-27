//! SRT server: accept connections, and hand each pending request to the caller
//! as a [`Request`] to authorize.
//!
//! [`Server::accept`] yields a [`Request`] for each incoming SRT connection,
//! before the handshake is finalized, classified by its stream-id `m=` mode into
//! one of two directions. The caller inspects [`Request::resource`] /
//! [`Request::stream_id`], makes an authorization decision, and either:
//!
//! - **[`Request::Publish`]**: [`Publish::accept`] with an [`Import`] (ingest the
//!   connection's MPEG-TS into an origin at a path) or [`Publish::reject`]. This
//!   is the contribution path (OBS, ffmpeg).
//! - **[`Request::Play`]**: [`Play::accept`] with an [`Export`] (re-mux a broadcast
//!   from an origin back to MPEG-TS and stream it down to the caller) or
//!   [`Play::reject`]. This is the egress path: a player (VLC, ffmpeg) pulls
//!   `srt://host:port?streamid=#!::r=<broadcast>,m=request`.
//!
//! Either `accept` runs the SRT handshake and then the session in one future. To learn the
//! handshake's outcome first (an embedder that admits or meters sessions needs it before the
//! session runs), call [`Publish::handshake`] / [`Play::handshake`] instead, which resolve
//! before any media flows, then [`Published::serve`] / [`Played::serve`] the session.
//!
//! This mirrors `moq-tokio`'s `Server` / `Request`, so the gateway stays
//! unopinionated about auth: the embedder (e.g. a relay verifying the stream id
//! as a JWT) owns that policy.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use kodecs_srt::MediaDirection;
use kodecs_srt::access::{
	AccessControlList, ConnectionMode, CoreRejectReason, RejectReason, ServerRejectReason, StandardAccessControlEntry,
};
use kodecs_srt::statistics::SocketStatistics;
use moq_mux::container::Frame;
use moq_mux::report;
use moq_net::clock::Instant;
use moq_net::origin;
use moq_net::transport::Wire;
use tokio::sync::watch;

use crate::health::Health;
use crate::rate::{self, Credit, Meter};
use crate::srt::{Connection, Incoming, Listener};
use crate::ts::Join;
use crate::{Encryption, ImportMode, Passphrase, Program, Refused, Result};

/// Why an SRT publish or subscribe was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reject {
	/// Authentication failed.
	Unauthorized,
	/// The authenticated caller is not allowed to access the resource.
	Forbidden,
	/// The service or resource is temporarily unavailable.
	Unavailable,
	/// The request or stream-id is malformed.
	BadRequest,
}

impl Reject {
	/// libsrt's predefined rejection for each, which a libsrt caller reports as 1401, 1403,
	/// 1503, or 1400 (2401, 2403, 2503, or 2400 on the wire, which adds 1000 to every reason).
	fn reason(self) -> RejectReason {
		RejectReason::Server(match self {
			Self::Unauthorized => ServerRejectReason::Unauthorized,
			Self::Forbidden => ServerRejectReason::Forbidden,
			Self::Unavailable => ServerRejectReason::Down,
			Self::BadRequest => ServerRejectReason::BadRequest,
		})
	}
}

/// Default SRT receive latency: the negotiated buffer that trades delay for loss
/// recovery. Override with [`Config::latency`].
const DEFAULT_LATENCY: Duration = Duration::from_millis(500);

/// How a [`Server`] listens or a [`Client`](crate::Client) calls.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Requested SRT latency in both directions, 500 ms by default. The larger of this
	/// and the peer's receive latency sets the export delay. Only remuxing needs at least a second.
	pub latency: Duration,

	/// The simulated host to bind on in place of real sockets, for benchmarks on
	/// `kio::clock::sim`. `None` binds real sockets.
	#[cfg(feature = "_sim")]
	pub sim: Option<crate::sim::Host>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			latency: DEFAULT_LATENCY,
			#[cfg(feature = "_sim")]
			sim: None,
		}
	}
}

impl Config {
	/// The latency, and the network to bind on.
	pub(crate) fn into_parts(self) -> (Duration, crate::srt::Network) {
		#[cfg(feature = "_sim")]
		return (self.latency, crate::srt::Network::new(self.sim));
		#[cfg(not(feature = "_sim"))]
		(self.latency, crate::srt::Network::Host)
	}
}

/// Stamps the muxer's paced runs for SRT's receiver clock.
///
/// Each run goes out immediately, including one that only carries a PCR. A slot
/// without an adjacent successor can be returned whole and needs splitting.
///
/// Release already follows PCR drift. Mapping its raw timestamps onto a second
/// fixed-rate clock would eventually make a slow source's packets expire at the sender.
/// Only the semantic muxer needs a pacer to preserve reordered media timestamps, and it
/// tracks the [`Drift`] of a slow media clock for the same reason.
struct Egress {
	stamps: Stamps,
	/// The most one SRT payload carries ([`Connection::max_payload`]).
	max_payload: usize,
}

/// Where [`Egress`] takes each run's send time from.
enum Stamps {
	Passthrough,
	Semantic {
		pacer: moq_mux::Pacer,
		floor: Option<Instant>,
		discontinuity: u64,
		drift: Option<Drift>,
	},
}

/// How long every run must be stamped late before the egress follows a slow clock.
///
/// Long enough that a stall's backlog can't move the stamps on its own (punctual runs
/// resume within it), short enough that each step is a sliver of the drift: at 25 ppm,
/// a quarter of a millisecond.
const DRIFT_WINDOW: Duration = Duration::from_secs(10);

/// The least lateness of any run stamped since `since`.
///
/// The zero-lead pacer pins its anchor to the earliest arrival and never moves it later,
/// so a publisher clock running slow of the wall clock (25 ppm is 1.08 s in twelve hours)
/// stamps each run a little further in the past, until SRT's sender expires every packet
/// (anything older than 125% of the latency, at least a second). Once every run across a
/// [`DRIFT_WINDOW`] was late, the anchor moves later by the least of those lags: the one
/// shift that would have stamped none of them past its send. The whole anchor moves, so
/// reordered timestamps keep their spacing.
struct Drift {
	since: Instant,
	behind: Duration,
}

impl Egress {
	fn new(passthrough: bool, max_payload: usize) -> Self {
		let stamps = if passthrough {
			Stamps::Passthrough
		} else {
			Stamps::Semantic {
				pacer: Default::default(),
				floor: None,
				discontinuity: 0,
				drift: None,
			}
		};
		Self { stamps, max_payload }
	}

	/// Stamp one muxer run and split it into SRT payloads.
	///
	/// A clock change makes this run the new live edge. Keeping the old anchor would
	/// collapse a rewound timeline onto the first packet's instant or stamp resumed
	/// packets so far in the past that SRT drops them.
	fn push(&mut self, frame: &Frame, discontinuity: u64, now: Instant) -> Vec<(Instant, bytes::Bytes)> {
		let send_at = match &mut self.stamps {
			Stamps::Passthrough => now,
			Stamps::Semantic {
				pacer,
				floor,
				discontinuity: previous,
				drift,
			} => {
				let at = if discontinuity == *previous {
					let at = pacer.pace(frame.timestamp, now);
					follow(pacer, drift, frame, at, now)
				} else {
					*previous = discontinuity;
					*drift = None;
					pacer.hurry(frame.timestamp, now)
				};
				clamp_to_floor(at, floor)
			}
		};
		(0..frame.payload.len())
			.step_by(self.max_payload)
			.map(|from| {
				(
					send_at,
					frame
						.payload
						.slice(from..(from + self.max_payload).min(frame.payload.len())),
				)
			})
			.collect()
	}
}

/// The options a [`Server`] listens and a [`Client`](crate::Client) calls with: `latency` both
/// ways. Fails if it is past the handshake's 16-bit milliseconds.
pub(crate) fn options(latency: Duration) -> std::io::Result<kodecs_srt::Config> {
	kodecs_srt::Config::default()
		.with_latency(latency)
		.and_then(|options| options.with_peer_latency(latency))
		.map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
}

/// The IPv4 and UDP header bytes kodecs-srt adds to every packet it counts, whatever the
/// address family, so subtracting them leaves the SRT packet.
const IP_UDP_HEADERS: u64 = 20 + 8;

/// A cumulative byte count of SRT packets, without the IP and UDP headers kodecs-srt estimates.
fn srt_bytes(all_bytes: u64, packets: u64) -> u64 {
	all_bytes.saturating_sub(packets.saturating_mul(IP_UDP_HEADERS))
}

/// Each report a connection's statistics take, ending with the connection's final one.
fn reports(statistics: watch::Receiver<SocketStatistics>) -> impl Stream<Item = SocketStatistics> + Unpin {
	Box::pin(futures_util::stream::unfold(statistics, |mut statistics| async move {
		// Yields a report sent just before the connection ended, then the end.
		statistics.changed().await.ok()?;
		let report = statistics.borrow_and_update().clone();
		Some((report, statistics))
	}))
}

/// Run `serve`, which owns the socket and drops it, beside recording the socket's `statistics`
/// on `wire`, `health`, and an import's `link`, and return once both end: the reports end with the
/// connection, so an embedder that drops its stats guard once this returns has every report
/// counted. Dropping it early stops recording too.
async fn settled<T>(
	statistics: watch::Receiver<SocketStatistics>,
	wire: Wire,
	health: Health,
	link: Option<report::Ingest>,
	serve: impl Future<Output = T>,
) -> T {
	let (result, ()) = futures_util::future::join(serve, record(reports(statistics), wire, health, link)).await;
	result
}

/// Record each report's cumulative bytes on `wire`, and its link on `health` and `link`.
///
/// Each retransmission replaces a sent copy declared lost, by the peer's report or a timeout, so
/// their bytes are the lost bytes. They stay part of the sent bytes whatever the peer reports, and
/// zero on an import, which sends no media.
async fn record(
	mut reports: impl Stream<Item = SocketStatistics> + Unpin,
	wire: Wire,
	mut health: Health,
	link: Option<report::Ingest>,
) {
	while let Some(stats) = reports.next().await {
		wire.set_sent_bytes(srt_bytes(stats.tx_all_bytes, stats.tx_all_packets));
		wire.set_received_bytes(srt_bytes(stats.rx_all_bytes, stats.rx_all_packets));
		wire.set_lost_bytes(srt_bytes(stats.tx_retransmit_bytes, stats.tx_retransmit_data));
		health.update(&stats);
		if let Some(link) = &link {
			link.set(health.ingest());
		}
	}
	health.finish();
}

/// An SRT server that yields each incoming connection's pending request as a
/// [`Request`].
///
/// Build it with [`bind`](Self::bind), then loop on [`accept`](Self::accept).
/// Each [`Request`] is produced before the SRT handshake is finalized, so the
/// caller can authorize (and pick the broadcast path) before any media flows.
pub struct Server {
	listener: Listener,
}

impl Server {
	/// Bind an SRT listener on `addr` (SRT has no well-known port; 9000 is common), as
	/// `config` says.
	pub async fn bind(addr: SocketAddr, config: Config) -> Result<Self> {
		let (latency, network) = config.into_parts();
		let listener = Listener::bind(&network, addr, options(latency)?).await?;
		Ok(Self { listener })
	}

	/// Serve SRT on its share of a UDP port demuxed beside QUIC, such as
	/// `moq_relay::Relay::srt`'s, as `config` says, so callers dial the QUIC port.
	///
	/// Each caller's address is pinned to SRT once its handshake completes, and released when
	/// its connection ends. [`accept`](Self::accept) returns `None` once the port's listening
	/// sockets are released. Fails with [`Error::Io`](crate::Error::Io) outside a tokio runtime,
	/// which runs the listener.
	#[cfg(feature = "demux")]
	pub fn feed(srt: moq_tokio::quic::demux::Srt, config: Config) -> Result<Self> {
		let (latency, _) = config.into_parts();
		let listener = Listener::feed(srt, options(latency)?)?;
		Ok(Self { listener })
	}

	/// The address the listener is bound to, with any `:0` port resolved, or the demuxed port's
	/// it was fed from.
	pub fn local_addr(&self) -> SocketAddr {
		self.listener.local_addr()
	}

	/// Wait for the next connection that wants to publish or play.
	///
	/// Connections whose stream id can't be routed (no usable resource name) are
	/// rejected internally and skipped, so every [`Request`] returned is
	/// actionable. Returns `None` only once the shared port of a `feed` listener is gone; a
	/// bound one never stops accepting.
	pub async fn accept(&mut self) -> Option<Request> {
		self.incoming(None).await
	}

	/// Accept publishes for a single broadcast, rejecting plays. A missing or empty stream ID
	/// selects `broadcast`, and callers without an explicit mode publish.
	pub async fn accept_publish(&mut self, broadcast: &moq_net::Path) -> Option<Publish> {
		while let Some(request) = self.incoming(Some((broadcast.as_str(), ConnectionMode::Publish))).await {
			match request {
				Request::Publish(publish) => return Some(publish),
				Request::Play(play) => reject_log(play.0.request, Reject::Forbidden, play.0.peer),
			}
		}
		None
	}

	/// Accept plays for a single broadcast, rejecting publishes. A missing or empty stream ID
	/// selects `broadcast`, and callers without an explicit mode play.
	pub async fn accept_play(&mut self, broadcast: &moq_net::Path) -> Option<Play> {
		while let Some(request) = self.incoming(Some((broadcast.as_str(), ConnectionMode::Request))).await {
			match request {
				Request::Play(play) => return Some(play),
				Request::Publish(publish) => reject_log(publish.0.request, Reject::Forbidden, publish.0.peer),
			}
		}
		None
	}

	async fn incoming(&mut self, default: Option<(&str, ConnectionMode)>) -> Option<Request> {
		while let Some(request) = self.listener.accept().await {
			let peer = request.remote();
			let Some((resource, mode)) = parse_stream_id(request.stream_id(), default) else {
				// The stream id is where encoders put their token (`#!::m=publish,jwt=...`), so log
				// only its length: the embedder redacts what it logs from the `Request`.
				tracing::warn!(%peer, stream_id_len = ?request.stream_id().map(str::len), "rejecting SRT: no usable stream id");
				reject_log(request, Reject::BadRequest, peer);
				continue;
			};

			let stream_id = request.stream_id().map(str::to_string);
			let pending = Pending {
				request,
				resource,
				stream_id,
				peer,
			};

			// `m=request` reads a broadcast out; everything else publishes one in.
			return Some(match mode {
				ConnectionMode::Request => Request::Play(Play(pending)),
				_ => Request::Publish(Publish(pending)),
			});
		}

		None
	}
}

/// Common state behind a pending [`Request`]: the SRT connection plus the
/// routing info parsed from its stream id.
struct Pending {
	request: Incoming,
	/// The `r=` value, bare stream ID, or single-broadcast listener's fallback path.
	resource: String,
	/// The raw stream id string, if any. Exposed so an embedder can parse its own
	/// fields out of it (e.g. a token in `u=` or a custom key).
	stream_id: Option<String>,
	peer: SocketAddr,
}

impl Pending {
	/// Complete the handshake with `encryption`, or in plaintext without one, for a connection
	/// that carries media `direction` from here. kodecs-srt refuses a caller whose encryption does
	/// not match, or whose keys are too short, with libsrt's reason, and this fails with
	/// [`Error::Refused`](crate::Error::Refused) naming it.
	async fn accept(self, encryption: Option<&Encryption>, direction: MediaDirection) -> Result<Connection> {
		let encrypt = encryption.map(|encryption| encryption.toward(direction));
		let reason = match self.request.accept(encrypt).await? {
			Ok(connection) => return Ok(connection),
			Err(reason) => reason,
		};
		let refused = match reason {
			RejectReason::Core(CoreRejectReason::BadSecret) => Refused::Passphrase,
			RejectReason::Core(CoreRejectReason::Unsecure) if encryption.is_some() => Refused::Unencrypted,
			RejectReason::Core(CoreRejectReason::Unsecure) => Refused::Encrypted,
			_ => Refused::Invalid,
		};
		tracing::debug!(peer = %self.peer, %reason, "SRT handshake refused");
		Err(refused.into())
	}
}

/// What an accepted SRT connection wants: to contribute media ([`Publish`]) or to
/// view it ([`Play`]).
///
/// Yielded by [`Server::accept`], classified by the stream id's `m=` mode.
/// Inspect [`resource`](Self::resource) / [`stream_id`](Self::stream_id), then
/// [`reject`](Self::reject), [`handshake_encryption`](Self::handshake_encryption),
/// or match to handle each direction separately. Dropping it drops the connection.
#[non_exhaustive]
pub enum Request {
	/// A client pushing media in (OBS, ffmpeg). Ingest it with [`Publish::accept`].
	Publish(Publish),
	/// A client pulling media out (VLC, ffmpeg) with `m=request`. Serve it with [`Play::accept`].
	Play(Play),
}

impl Request {
	/// The `r=` value, bare stream ID, or single-broadcast listener's fallback path.
	pub fn resource(&self) -> &str {
		match self {
			Request::Publish(r) => r.resource(),
			Request::Play(r) => r.resource(),
		}
	}

	/// The raw SRT stream id, if the client supplied one.
	pub fn stream_id(&self) -> Option<&str> {
		match self {
			Request::Publish(r) => r.stream_id(),
			Request::Play(r) => r.stream_id(),
		}
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		match self {
			Request::Publish(r) => r.peer(),
			Request::Play(r) => r.peer(),
		}
	}

	/// Reject either direction with a verdict the caller can distinguish on the wire.
	pub async fn reject(self, reason: Reject) -> Result<()> {
		match self {
			Self::Publish(publish) => publish.reject(reason).await,
			Self::Play(play) => play.reject(reason).await,
		}
	}

	/// Complete the handshake in the requested direction, in plaintext for `None`.
	///
	/// Returns [`Error::Refused`](crate::Error::Refused) if the caller's encryption does
	/// not match or its AES key is shorter than [`Encryption::key_size`].
	pub async fn handshake_encryption(self, encryption: Option<&Encryption>) -> Result<Connected> {
		match self {
			Self::Publish(publish) => publish.handshake_encryption(encryption).await.map(Connected::Publish),
			Self::Play(play) => play.handshake_encryption(encryption).await.map(Connected::Play),
		}
	}
}

/// A [`Request`] whose handshake completed. Serve it without specifying encryption again,
/// or drop it to close the connection.
#[non_exhaustive]
pub enum Connected {
	/// Receive the caller's media with [`Published::serve`].
	Publish(Published),
	/// Send media to the caller with [`Played::serve`].
	Play(Played),
}

/// A pending SRT publish (contribution), waiting on the caller to authorize it.
///
/// Inspect [`resource`](Self::resource) / [`stream_id`](Self::stream_id), then
/// either [`accept`](Self::accept) the publish into an origin at a chosen
/// broadcast path or [`reject`](Self::reject) it. Dropping it without either
/// drops the connection.
pub struct Publish(Pending);

impl Publish {
	/// The stream ID's resource, or the single-broadcast listener's path when omitted.
	pub fn resource(&self) -> &str {
		&self.0.resource
	}

	/// The raw SRT stream id, if the client supplied one.
	///
	/// Conventionally just a resource path, but an embedder can treat it (or a
	/// field within it) as a token to authenticate the publish.
	pub fn stream_id(&self) -> Option<&str> {
		self.0.stream_id.as_deref()
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		self.0.peer
	}

	/// Complete the SRT handshake, encrypting with `passphrase` when there is one, without
	/// reading any media.
	///
	/// Resolves once the caller is connected, or fails with [`Error::Refused`](crate::Error::Refused) when its
	/// encryption does not match, so an embedder can tell a refused caller from a started
	/// session before admitting, metering, or logging it. Then [`Published::serve`] the
	/// session, or drop the handle to close it.
	///
	/// A completed handshake proves the caller's keys unwrap with `passphrase`, not that it
	/// holds the passphrase now: a replayed key exchange completes it too, though without
	/// the keys it carries the replayer can neither send nor read media.
	#[deprecated(note = "use `handshake_encryption` instead, removed in 0.23")]
	pub async fn handshake(self, passphrase: Option<&Passphrase>) -> Result<Published> {
		let encryption = passphrase.map(|passphrase| Encryption::new(passphrase.clone()));
		self.handshake_encryption(encryption.as_ref()).await
	}

	/// Complete the SRT handshake with the configured encryption.
	///
	/// Fails with [`Error::Refused`](crate::Error::Refused) for a caller whose encryption does not
	/// match, or whose AES key is shorter than [`Encryption::key_size`].
	pub async fn handshake_encryption(self, encryption: Option<&Encryption>) -> Result<Published> {
		let peer = self.0.peer;
		let socket = self.0.accept(encryption, MediaDirection::Receive).await?;
		Ok(Published {
			socket,
			peer,
			encrypted: encryption.is_some(),
		})
	}

	/// Accept the publish: [`handshake`](Self::handshake) with the [`Import`]'s passphrase,
	/// then [`serve`](Published::serve) it.
	pub async fn accept(self, import: Import<'_>) -> Result<()> {
		let encryption = import.encryption()?;
		import.selection()?;
		self.handshake_encryption(encryption.as_ref())
			.await?
			.serve_inner(import)
			.await
	}

	/// Reject the publish with a verdict the client can distinguish on the wire.
	///
	/// This hands the verdict to the listener, which sends it even if the [`Server`] has
	/// since been dropped.
	pub async fn reject(self, reason: Reject) -> Result<()> {
		Ok(self.0.request.reject(reason.reason())?)
	}
}

/// An SRT publish whose handshake completed, waiting to [`serve`](Self::serve) its media.
///
/// Dropping it closes the connection without reading any media.
pub struct Published {
	socket: Connection,
	peer: SocketAddr,
	encrypted: bool,
}

#[expect(deprecated, reason = "retain the 0.22 compatibility fields until 0.23")]
impl Published {
	/// Announce the [`Import`]'s broadcast in its publisher and pump the connection's MPEG-TS
	/// into it, published as its ingest says, until the client disconnects.
	///
	/// The import's encryption is checked against the completed handshake.
	///
	/// The publisher is whatever the caller wants the media published into (e.g. a
	/// relay's shared origin, optionally scoped per the authenticated token). This
	/// future resolves when the connection ends, so callers usually run it on its
	/// own task.
	///
	/// Once the stream ends, the finished broadcast stays up for the ingest's
	/// [linger](moq_mux::Ingest::linger), and the future resolves after that. Dropping the
	/// future ends the linger early. The ingest's [stop](moq_mux::Ingest::stop) ends the stream
	/// there and skips the linger. A socket or demux error, a client gone silent instead of
	/// shutting down, or a publisher past its [`Import::rate`] cap plus burst
	/// ([`Error::RateLimited`](crate::Error::RateLimited)), closes the connection and the
	/// broadcast at once.
	///
	/// The ingest's max age is unrelated to the SRT receive latency [`Server::bind`]
	/// negotiates, which is a transport buffer on this hop.
	pub async fn serve(self, import: Import<'_>) -> Result<()> {
		if import.encryption.is_some() || import.passphrase.is_some() {
			self.socket.abort();
			return Err(crate::Error::EncryptionOnServe);
		}
		self.serve_inner(import).await
	}

	async fn serve_inner(self, import: Import<'_>) -> Result<()> {
		let Self {
			socket,
			peer,
			encrypted,
		} = self;
		let latency = socket.negotiated().latency();
		tracing::info!(%peer, path = %import.broadcast, ?latency, encrypted, "SRT publish accepted");
		serve_publish(socket, peer, import).await
	}
}

/// A pending SRT play (egress, `m=request`), waiting on the caller to authorize it.
///
/// The viewing counterpart of [`Publish`]: inspect [`resource`](Self::resource) /
/// [`stream_id`](Self::stream_id), then [`accept`](Self::accept) to serve a
/// broadcast from an origin down to the caller, or [`reject`](Self::reject) it.
/// Dropping it without either drops the connection.
pub struct Play(Pending);

impl Play {
	/// The stream ID's resource, or the single-broadcast listener's path when omitted.
	pub fn resource(&self) -> &str {
		&self.0.resource
	}

	/// The raw SRT stream id, if the client supplied one.
	///
	/// As with a publish, an embedder can treat this as a token to authorize the
	/// viewer.
	pub fn stream_id(&self) -> Option<&str> {
		self.0.stream_id.as_deref()
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		self.0.peer
	}

	/// Complete the SRT handshake, encrypting with `passphrase` when there is one, without
	/// sending any media.
	///
	/// As [`Publish::handshake`]: resolves once the caller is connected, or fails with
	/// [`Error::Refused`](crate::Error::Refused) when its encryption does not match. Then [`Played::serve`] the
	/// session, or drop the handle to close it.
	#[deprecated(note = "use `handshake_encryption` instead, removed in 0.23")]
	pub async fn handshake(self, passphrase: Option<&Passphrase>) -> Result<Played> {
		let encryption = passphrase.map(|passphrase| Encryption::new(passphrase.clone()));
		self.handshake_encryption(encryption.as_ref()).await
	}

	/// Complete the SRT handshake with the configured encryption.
	///
	/// Fails with [`Error::Refused`](crate::Error::Refused) for a caller whose encryption does not
	/// match, or whose AES key is shorter than [`Encryption::key_size`].
	pub async fn handshake_encryption(self, encryption: Option<&Encryption>) -> Result<Played> {
		let peer = self.0.peer;
		let socket = self.0.accept(encryption, MediaDirection::Send).await?;
		Ok(Played {
			socket,
			peer,
			encrypted: encryption.is_some(),
		})
	}

	/// Accept the play: [`handshake`](Self::handshake) with the [`Export`]'s passphrase,
	/// then [`serve`](Played::serve) it.
	pub async fn accept(self, export: Export<'_>) -> Result<()> {
		let encryption = export.encryption()?;
		self.handshake_encryption(encryption.as_ref())
			.await?
			.serve_inner(export)
			.await
	}

	/// Reject the play with a verdict the client can distinguish on the wire.
	///
	/// As with a publish, the listener sends it even if the [`Server`] has since been dropped.
	pub async fn reject(self, reason: Reject) -> Result<()> {
		Ok(self.0.request.reject(reason.reason())?)
	}
}

/// An SRT play whose handshake completed, waiting to [`serve`](Self::serve) its media.
///
/// Dropping it closes the connection without sending any media.
pub struct Played {
	socket: Connection,
	peer: SocketAddr,
	encrypted: bool,
}

#[expect(deprecated, reason = "retain the 0.22 compatibility fields until 0.23")]
impl Played {
	/// Resolve the [`Export`]'s broadcast in its subscriber and stream its MPEG-TS
	/// down to the caller until either side ends.
	///
	/// The export's encryption is checked against the completed handshake.
	///
	/// Waits for the broadcast to be announced (so a caller may connect before the
	/// publisher), cancelling cleanly if the caller disconnects first. A broadcast that
	/// already finished, which its publisher keeps up for a [linger](moq_mux::Ingest::linger),
	/// counts as absent: the caller waits for the next live one rather than replaying its end.
	/// One that finishes while it plays still drains. This future
	/// resolves when playback ends, so callers usually run it on its own task.
	pub async fn serve(self, export: Export<'_>) -> Result<()> {
		if export.encryption.is_some() || export.passphrase.is_some() {
			self.socket.abort();
			return Err(crate::Error::EncryptionOnServe);
		}
		self.serve_inner(export).await
	}

	async fn serve_inner(self, export: Export<'_>) -> Result<()> {
		let Self {
			socket,
			peer,
			encrypted,
		} = self;
		let send_latency = socket.negotiated().peer_latency();
		tracing::info!(%peer, path = %export.broadcast, ?send_latency, encrypted, "SRT play accepted");
		serve_subscribe(socket, peer, export, Join::Live).await
	}
}

/// Where and how an SRT ingest publishes: [`Publish::accept`], or [`Client::pull`](crate::Client::pull).
#[non_exhaustive]
pub struct Import<'a> {
	/// The producer the media is published into.
	pub publisher: &'a origin::Producer,
	/// The broadcast to publish, relative to the producer's root.
	pub broadcast: moq_net::Path,
	/// How the ingested broadcast is published.
	pub ingest: moq_mux::Ingest,
	/// Publish one program of a multi-program feed, or each as its own broadcast under
	/// [`broadcast`](Self::broadcast). `None` (the default) fails an ingest whose PAT lists
	/// more than one in semantic mode.
	#[deprecated(note = "use `mode` instead, removed in 0.23")]
	pub program: Option<Program>,
	/// How the MPEG-TS feed is imported.
	pub mode: ImportMode,
	/// Where the connection's wire bytes are counted, which an embedder registers a clone of
	/// with [`stats::Session::wire`](moq_net::stats::Session::wire) before accepting, and holds the
	/// guard it returns until the accepting future resolves, since dropping it ends the registration.
	/// It holds SRT packet bytes, headers and retransmits included, without IP and UDP.
	pub wire: Wire,
	/// The passphrase the connection encrypts with, or `None` (the default) for plaintext.
	/// A caller whose encryption does not match is refused during the handshake. Used by `accept`
	/// and [`Client`](crate::Client); `serve` rejects it when the handshake was plaintext.
	#[deprecated(note = "use `encryption` instead, removed in 0.23")]
	pub passphrase: Option<Passphrase>,
	/// The encryption used by the connection. A listener refuses a caller whose AES key is
	/// shorter than its [`Encryption::key_size`].
	pub encryption: Option<Encryption>,
	/// A live cap on the MPEG-TS the publisher sends, or `None` (the default) to never cap it.
	///
	/// SRT has no receiver backpressure, so the ingest closes the session with
	/// [`Error::RateLimited`](crate::Error::RateLimited) once the MPEG-TS the socket yields runs
	/// past the cap plus its burst. That counts whole TS packets, null padding included, so size
	/// the cap to the publisher's multiplex rate; SRT, UDP, and IP headers stay outside it, as do
	/// packets SRT drops before delivering them, so it caps what ingests, not the link. A burst
	/// shorter than one full SRT data packet at the cap's rate stretches to fit one; a message
	/// SRT reassembles from several packets still has to fit the burst. Clones share the
	/// cap, with independent credit for each session.
	pub rate: Option<moq_net::bandwidth::Limit>,
}

#[expect(deprecated, reason = "retain the 0.22 compatibility fields until 0.23")]
impl<'a> Import<'a> {
	pub(crate) fn selection(&self) -> Result<ImportMode> {
		if self.program.is_some() && self.mode != ImportMode::default() {
			return Err(crate::Error::ProgramModeConflict);
		}
		Ok(match (self.mode, self.program) {
			(mode, None) => mode,
			(_, Some(program)) => ImportMode::Semantic(Some(program)),
		})
	}

	pub(crate) fn encryption(&self) -> Result<Option<Encryption>> {
		match (&self.encryption, &self.passphrase) {
			(Some(_), Some(_)) => Err(crate::Error::EncryptionConflict),
			(Some(encryption), None) => Ok(Some(encryption.clone())),
			(None, Some(passphrase)) => Ok(Some(Encryption::new(passphrase.clone()))),
			(None, None) => Ok(None),
		}
	}

	/// Publish into `publisher` under `broadcast` with the default [`Ingest`](moq_mux::Ingest),
	/// refusing a multiplex.
	pub fn new(publisher: &'a origin::Producer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			publisher,
			broadcast: broadcast.into(),
			ingest: moq_mux::Ingest::default(),
			program: None,
			mode: ImportMode::default(),
			wire: Wire::new(),
			passphrase: None,
			encryption: None,
			rate: None,
		}
	}
}

/// Where and how an SRT egress reads its broadcast: [`Play::accept`], or
/// [`Client::publish`](crate::Client::publish).
#[non_exhaustive]
pub struct Export<'a> {
	/// The consumer the broadcast is read from.
	pub subscriber: &'a origin::Consumer,
	/// The broadcast to send, relative to the consumer's root.
	pub broadcast: moq_net::Path,
	/// How long to wait for the same publisher identity, or when [stitching](Self::stitch) a
	/// replacement, to come back once the broadcast ends, carrying on with the same stream.
	/// Zero (the default) follows only an identity already serving, else ends the stream.
	pub follow: Duration,
	/// Follow another publisher identity replacing the broadcast, as a full program switch on
	/// the same SRT connection. Off by default, which ends the stream with
	/// [`moq_mux::Error::Replaced`].
	pub stitch: bool,
	/// Release the original multiplex on its PCR clock, with no minimum added to the SRT latency.
	pub passthrough: bool,
	/// Where the connection's wire bytes are counted, which an embedder registers a clone of
	/// with [`stats::Session::wire`](moq_net::stats::Session::wire) before accepting, and holds the
	/// guard it returns until the accepting future resolves, since dropping it ends the registration.
	/// It holds SRT packet bytes, headers and retransmits included, without IP and UDP.
	/// Its lost bytes are those sent again to repair loss.
	pub wire: Wire,
	/// The passphrase the connection encrypts with, or `None` (the default) for plaintext.
	/// A caller whose encryption does not match is refused during the handshake. Used by `accept`
	/// and [`Client`](crate::Client); `serve` rejects it when the handshake was plaintext.
	#[deprecated(note = "use `encryption` instead, removed in 0.23")]
	pub passphrase: Option<Passphrase>,
	/// The encryption used by the connection. A listener refuses a caller whose AES key is
	/// shorter than its [`Encryption::key_size`].
	pub encryption: Option<Encryption>,
	/// A live cap on the media sent, retransmissions included, or `None` (the default) to never
	/// cap it.
	///
	/// Remuxed pulls count elementary stream bytes and each emitted null padding packet (188 bytes),
	/// so leave headroom for MPEG-TS, SRT, and UDP overhead. A nonzero initial cap also sets the remuxer's
	/// catalog padding ceiling for this session. Raising it later does not raise that ceiling,
	/// while starting paused at zero keeps the default ceiling. Uncapped pulls use that default.
	/// [`passthrough`](Self::passthrough) counts whole TS packets, whose muxing the publisher
	/// chose, and a retransmission counts its whole payload.
	///
	/// A group that starts past the cap plus its burst is skipped. One that started goes out to
	/// its end, paced to the cap, so a frame larger than the burst arrives late rather than cut.
	/// Audio waits behind such a video group, up to a burst of it. A retransmission without spare
	/// credit is not sent. A zero cap pauses the media. A burst shorter than one full SRT data
	/// packet at the cap's rate stretches to fit one. Clones share the cap, with independent
	/// credit for each session.
	///
	/// A skipped group still counts in the viewer's [`Traffic`](moq_net::stats::Traffic), which is
	/// taken as the media is muxed. [`wire`](Self::wire) counts what was sent.
	pub rate: Option<moq_net::bandwidth::Limit>,
}

#[expect(deprecated, reason = "retain the 0.22 compatibility fields until 0.23")]
impl<'a> Export<'a> {
	/// Send `broadcast` from `subscriber`, ending the stream when its publisher does.
	pub fn new(subscriber: &'a origin::Consumer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			subscriber,
			broadcast: broadcast.into(),
			follow: Duration::ZERO,
			stitch: false,
			passthrough: false,
			wire: Wire::new(),
			passphrase: None,
			encryption: None,
			rate: None,
		}
	}

	pub(crate) fn encryption(&self) -> Result<Option<Encryption>> {
		match (&self.encryption, &self.passphrase) {
			(Some(_), Some(_)) => Err(crate::Error::EncryptionConflict),
			(Some(encryption), None) => Ok(Some(encryption.clone())),
			(None, Some(passphrase)) => Ok(Some(Encryption::new(passphrase.clone()))),
			(None, None) => Ok(None),
		}
	}
}

/// Reject a connection request, logging (but not propagating) a send failure.
/// Used for connections the server drops itself, before they reach the caller.
fn reject_log(request: Incoming, reason: Reject, peer: SocketAddr) {
	if let Err(err) = request.reject(reason.reason()) {
		tracing::debug!(%peer, %err, "failed to send SRT rejection");
	}
}

/// Pump SRT payloads into the origin and keep the finished broadcast for its linger, unless
/// the ingest's [stop](moq_mux::Ingest::stop) fires.
///
/// A failed ingest, past its cap, with media that won't demux, or whose publisher went silent, aborts the connection rather
/// than draining it, so a publisher that keeps sending can't hold the verdict back.
pub(crate) async fn serve_publish(mut socket: Connection, peer: SocketAddr, mut import: Import<'_>) -> Result<()> {
	let path = import.broadcast.clone();
	let linger = import.ingest.linger;
	let stop = import.ingest.stop.clone();
	let latency = socket.negotiated().latency();
	let health = Health::new(peer, path.clone(), MediaDirection::Receive, latency);
	// The gateway's reports, with this connection's link on the broadcasts it feeds.
	let link = import.ingest.report.take().map(|reports| {
		let link = report::Ingest::default();
		import.ingest.report = Some(reports.with_ingest(link.clone()));
		link
	});
	// Finishing writes the final report, so it waits for the connection's last statistics.
	let (publisher, stopped) = settled(socket.statistics(), import.wire.clone(), health, link, async {
		let result = ingest(&mut socket, import).await;
		let stopped = stop.is_stopped();
		if stopped || result.is_err() {
			socket.abort();
		} else {
			drop(socket);
		}
		result.map(|publisher| (publisher, stopped))
	})
	.await?;
	let publisher = if stopped {
		publisher.finish_partial(linger)?
	} else {
		publisher.finish(linger)?
	};
	tracing::info!(%path, ?linger, "SRT ingest ended, serving the finished broadcast");
	tokio::select! {
		() = publisher.wait() => {}
		() = stop.stopped() => {}
	}
	Ok(())
}

/// Demux what the publisher sends into `import` until it shuts the connection down or the ingest
/// stops, failing past the cap, on media that won't demux, or once the publisher goes silent.
async fn ingest(socket: &mut Connection, import: Import<'_>) -> Result<crate::ts::Publisher> {
	let selection = import.selection()?;
	let path = import.broadcast.as_str();
	// A budget of its own, so this publisher's newest groups never crowd out another's.
	let limited = (import.ingest.live_edges).map(|limit| import.publisher.clone().with_live_edges(Some(limit)));
	let origin = limited.as_ref().unwrap_or(import.publisher);
	let mut publisher = crate::ts::Publisher::new(origin, path, import.ingest.catalog(), selection)?;
	let mut limit = import.rate;
	let mut meter = Meter::new(limit.as_mut().and_then(|limit| limit.get()), Instant::now());
	loop {
		let next = tokio::select! {
			biased;
			cap = rate::changed(&mut limit) => {
				meter.set(cap, Instant::now());
				continue;
			}
			() = import.ingest.stop.stopped() => return Ok(publisher),
			next = socket.recv() => next,
		};
		let Some((sent, bytes)) = next else {
			// Only a peer's shutdown is the end of the media; silence or a failure drops the
			// publisher, which aborts the broadcast.
			socket.ended().await?;
			return Ok(publisher);
		};
		meter
			.charge(bytes.len() as u64, Instant::now())
			.map_err(|cap| crate::Error::RateLimited { cap })?;
		// Only semantic ingest anchors on the SRT send time. Passthrough follows PCR.
		let sent = kio::clock::wall().checked_sub(Instant::now().saturating_duration_since(sent));
		publisher.feed(bytes, sent)?;
	}
}

/// Watch the caller throughout lookup, follow and every potentially backpressured send.
pub(crate) async fn serve_subscribe(
	socket: Connection,
	peer: SocketAddr,
	export: Export<'_>,
	join: Join,
) -> Result<()> {
	let latency = socket.negotiated().peer_latency();
	let health = Health::new(peer, export.broadcast.clone(), MediaDirection::Send, latency);
	let statistics = socket.statistics();
	let max_payload = socket.max_payload();
	let credit = socket.credit();
	let (sender, closed) = socket.into_egress();
	settled(
		statistics,
		export.wire.clone(),
		health,
		None,
		forward(export, join, latency, max_payload, credit, sender, closed),
	)
	.await
}

async fn forward(
	export: Export<'_>,
	join: Join,
	latency: Duration,
	max_payload: usize,
	credit: Credit,
	sender: tokio::sync::mpsc::Sender<(Instant, bytes::Bytes)>,
	closed: impl Future<Output = ()>,
) -> Result<()> {
	let options = crate::ts::Options {
		latency,
		follow: export.follow,
		stitch: export.stitch,
		passthrough: export.passthrough,
		join,
		max_mux_rate: export
			.rate
			.as_ref()
			.and_then(|limit| {
				let mut limit = limit.clone();
				limit.get()
			})
			.and_then(|cap| (cap.rate != moq_net::bandwidth::Rate::ZERO).then_some(cap.rate.as_bps())),
	};
	if let Some(limit) = export.rate {
		credit.cap(limit, Instant::now());
	}
	let send = async {
		let Some(mut subscriber) =
			crate::ts::Subscriber::new(export.subscriber, export.broadcast.as_str(), options).await?
		else {
			return Ok(());
		};
		let mut egress = Egress::new(export.passthrough, max_payload);
		let mut paced = rate::Egress::new(credit, export.passthrough);
		// The end of the media, reported once what waits for credit has gone out.
		let mut ended = None;
		loop {
			while let Some(payload) = paced.ready() {
				if sender.send(payload).await.is_err() {
					return Ok(());
				}
			}
			if paced.is_empty()
				&& let Some(ended) = ended
			{
				return ended;
			}
			tokio::select! {
				next = subscriber.next(), if ended.is_none() && !paced.is_full() => match next {
					Ok(Some(frame)) => {
						let now = Instant::now();
						let mut starts = frame.keyframe;
						for (at, payload) in egress.push(&frame, subscriber.discontinuity(), now) {
							paced.push(at, payload, std::mem::take(&mut starts), now);
						}
					}
					Ok(None) => ended = Some(Ok(())),
					Err(err) => ended = Some(Err(err)),
				},
				() = paced.wait() => {}
			}
		}
	};
	tokio::select! {
		biased;
		_ = closed => Ok(()),
		result = send => result,
	}
}

/// Fold `frame`'s lateness at `at` into the open [`Drift`] window, and once the window
/// closes, re-pin the pacer that much later. Returns the instant `frame` goes out at.
fn follow(pacer: &mut moq_mux::Pacer, drift: &mut Option<Drift>, frame: &Frame, at: Instant, now: Instant) -> Instant {
	let behind = now.saturating_duration_since(at);
	let window = drift.get_or_insert(Drift { since: now, behind });
	window.behind = window.behind.min(behind);
	if now.saturating_duration_since(window.since) < DRIFT_WINDOW {
		return at;
	}
	let shift = window.behind;
	*drift = None;
	if shift.is_zero() {
		return at;
	}
	// Pinning this run at its shifted instant moves the whole anchor by `shift`.
	pacer.hurry(frame.timestamp, at.saturating_add(shift))
}

/// Clamp a paced send instant up to the connection's first one, seeding that floor
/// on the first call.
///
/// The receiver anchors its TSBPD clock on the first packet, and an SRT packet
/// timestamp is `u32` microseconds relative to the socket epoch, so a later payload
/// stamped *before* the first underflows on the receiver -- it wraps ~4295s into the
/// future, and in-order TSBPD delivery stalls behind it after ~one packet. `pace`
/// paces a reordered B-frame *before* the current anchor, and at tune-in the anchor
/// sits at the first packet, so without this clamp that reorder underflows.
fn clamp_to_floor(send_at: Instant, floor: &mut Option<Instant>) -> Instant {
	send_at.max(*floor.get_or_insert(send_at))
}

/// A routed listener requires a resource and defaults to publish. Only a single-broadcast
/// listener supplies a fallback path and direction.
pub(crate) fn parse_stream_id(
	stream_id: Option<&str>,
	default: Option<(&str, ConnectionMode)>,
) -> Option<(String, ConnectionMode)> {
	let raw = stream_id.unwrap_or_default().trim();
	if raw.is_empty() {
		return default.map(|(name, mode)| (name.to_owned(), mode));
	}

	let mut mode = default.map_or(ConnectionMode::Publish, |(_, mode)| mode);
	if !raw.starts_with("#!::") {
		return Some((raw.to_owned(), mode));
	}
	let mut resource = None;
	for entry in raw.parse::<AccessControlList>().ok()?.0 {
		match StandardAccessControlEntry::try_from(entry) {
			Ok(StandardAccessControlEntry::ResourceName(name)) if !name.is_empty() => resource = Some(name),
			Ok(StandardAccessControlEntry::Mode(m)) => mode = m,
			_ => {}
		}
	}

	// A mode-only ACL can select a direction, but never a route.
	let name = resource.or_else(|| default.map(|(name, _)| name.to_owned()))?;
	Some((name, mode))
}

#[cfg(test)]
mod link_test;
#[cfg(test)]
mod pull_test;
#[cfg(test)]
mod test;
