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
//! This mirrors `moq-tokio`'s `Server` / `Request`, so the gateway stays
//! unopinionated about auth: the embedder (e.g. a relay verifying the stream id
//! as a JWT) owns that policy.

use std::net::SocketAddr;
use std::time::Duration;

use futures::{Stream, StreamExt};
use kodecs_srt::access::{
	AccessControlList, ConnectionMode, CoreRejectReason, RejectReason, ServerRejectReason, StandardAccessControlEntry,
};
use kodecs_srt::caller::ConnectionReject;
use kodecs_srt::options::{MediaDirection, SocketOptions};
use kodecs_srt::statistics::SocketStatistics;
use moq_mux::container::Frame;
use moq_net::clock::Instant;
use moq_net::origin;
use moq_net::transport::Wire;
use tokio::sync::watch;

use crate::srt::{Connection, Incoming, Listener};
use crate::{Error, Passphrase, Program, Result};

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
	/// SRT receive latency, negotiated at handshake time: the buffer that trades delay
	/// for loss recovery. 500 ms by default. It doubles as the MPEG-TS egress delay,
	/// for a [`Play`] or a client's publish, but no less than a second.
	pub latency: Duration,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			latency: DEFAULT_LATENCY,
		}
	}
}

/// SRT payload size for egress: 7 MPEG-TS packets (7 x 188), the de-facto
/// standard for TS-over-SRT and a clean fit under the typical SRT MTU.
const SRT_PAYLOAD: usize = 7 * 188;

/// Stamps the muxer's paced runs for SRT's receiver clock.
///
/// Each run goes out immediately, including one that only carries a PCR. A slot
/// without an adjacent successor can be returned whole and needs splitting.
///
/// Each payload is paced on the media clock: the [`Instant`] handed to `send` is
/// the payload's origin time feeding the receiver's TSBPD, which reconstructs the
/// inter-frame spacing from it. We don't know the live playhead when a subscriber
/// attaches, so the pacer anchors it for us -- the newest frame is "now" and
/// earlier frames map to proportionally earlier instants, re-anchoring whenever
/// the media outruns wall-clock (a tune-in burst, a catch-up, or producer drift).
/// The default zero lead is deliberate: the receiver owns the jitter buffer (the
/// SRT latency parameter), so the sender adds no lookahead of its own.
#[derive(Default)]
struct Egress {
	pacer: moq_mux::Pacer,
	/// The first payload's send instant, the floor every later one is clamped up to
	/// (see [`clamp_to_floor`]).
	floor: Option<Instant>,
	/// The muxer generation the pacer's anchor belongs to.
	discontinuity: u64,
}

impl Egress {
	/// Stamp one muxer run and split it into SRT payloads.
	///
	/// `discontinuity` is the muxer's counter for `frame`. A change means the muxer
	/// restarted its program clock (a marker breaking the timeline, or a switch to another
	/// publisher identity, whose timeline starts wherever its own does), so the anchor
	/// this pacer holds belongs to a timeline that no longer applies: mapping a new
	/// generation that starts earlier through it puts every frame of that span before the
	/// first packet, where the floor collapses all of them onto one instant and the
	/// receiver sees the program stop until the media climbs back. Make the frame
	/// the live edge instead, and pace the rest of the generation off it.
	fn push(&mut self, frame: &Frame, discontinuity: u64, now: Instant) -> Vec<(Instant, bytes::Bytes)> {
		let send_at = if discontinuity == self.discontinuity {
			self.pacer.pace(frame.timestamp, now)
		} else {
			self.pacer.hurry(frame.timestamp, now)
		};
		self.discontinuity = discontinuity;
		let send_at = clamp_to_floor(send_at, &mut self.floor);
		(0..frame.payload.len())
			.step_by(SRT_PAYLOAD)
			.map(|from| {
				(
					send_at,
					frame.payload.slice(from..(from + SRT_PAYLOAD).min(frame.payload.len())),
				)
			})
			.collect()
	}
}

/// How often a connection reports its statistics, and so how stale its [`Wire`] counts run
/// until it ends and reports the rest.
const STATISTICS_INTERVAL: Duration = Duration::from_millis(250);

/// The options a [`Server`] listens and a [`Client`](crate::Client) calls with: `latency` both
/// ways, and statistics often enough for [`track`].
pub(crate) fn options(latency: Duration) -> SocketOptions {
	let mut options = SocketOptions::default();
	options.sender.peer_latency = latency;
	options.receiver.latency = latency;
	options.session.statistics_interval = STATISTICS_INTERVAL;
	options
}

/// The IPv4 and UDP header bytes kodecs-srt adds to every packet it counts, whatever the
/// address family, so subtracting them leaves the SRT packet.
const IP_UDP_HEADERS: u64 = 20 + 8;

/// A cumulative byte count of SRT packets, without the IP and UDP headers kodecs-srt estimates.
fn srt_bytes(all_bytes: u64, packets: u64) -> u64 {
	all_bytes.saturating_sub(packets.saturating_mul(IP_UDP_HEADERS))
}

/// How often a connection logs its link health, so many connections don't flood the log.
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);

/// The way a connection carries media, and the latency it negotiated that way.
#[derive(Clone, Copy, Debug)]
struct Link {
	peer: SocketAddr,
	direction: MediaDirection,
	latency: Duration,
}

impl Link {
	fn log(&self, health: Health) {
		tracing::info!(
			peer = %self.peer,
			direction = ?self.direction,
			rtt = health.rtt.map(tracing::field::debug),
			lost = health.lost,
			retransmitted = health.retransmitted,
			too_late = health.too_late,
			buffered = ?health.buffered,
			latency = ?self.latency,
			"SRT link health"
		);
	}
}

/// What one direction of a connection did between two statistics reports: counts since the
/// first, the rest as of the second.
#[derive(Debug, PartialEq)]
struct Health {
	/// The smoothed round-trip time, once one is measured.
	rtt: Option<Duration>,
	/// Packets found missing: NAKed to a sender, gaps to a receiver.
	lost: u64,
	retransmitted: u64,
	/// Packets given up as too late to play, the one count that means the output has a hole.
	too_late: u64,
	/// The span of media held in the buffer, against the [`Link`]'s latency.
	buffered: Duration,
}

impl Health {
	fn between(direction: MediaDirection, since: &SocketStatistics, now: &SocketStatistics) -> Self {
		let count = |field: fn(&SocketStatistics) -> u64| field(now).saturating_sub(field(since));
		match direction {
			MediaDirection::Send => Self {
				rtt: now.tx_average_rtt,
				lost: count(|stats| stats.tx_loss_data),
				retransmitted: count(|stats| stats.tx_retransmit_data),
				too_late: count(|stats| stats.tx_dropped_data),
				buffered: now.tx_buffered_time,
			},
			MediaDirection::Receive => Self {
				rtt: now.rx_average_rtt,
				lost: count(|stats| stats.rx_loss_data),
				retransmitted: count(|stats| stats.rx_retransmit_data),
				too_late: count(|stats| stats.rx_dropped_data),
				buffered: now.rx_acknowledged_time,
			},
		}
	}
}

/// Record `socket`'s cumulative wire bytes on `wire`, from each statistics report until its
/// connection ends, and log the health of its `direction` every [`HEALTH_INTERVAL`] and once
/// more as it ends.
///
/// The task holds only the report stream, which ends with the connection, so it outlives
/// neither the socket nor the wait for the last report.
pub(crate) fn track(socket: &Connection, wire: Wire, direction: MediaDirection) -> tokio::task::JoinHandle<()> {
	let settings = socket.settings();
	let latency = match direction {
		MediaDirection::Send => settings.send_tsbpd_latency,
		MediaDirection::Receive => settings.recv_tsbpd_latency,
	};
	let link = Link {
		peer: settings.remote,
		direction,
		latency,
	};
	tokio::spawn(record(reports(socket.statistics()), wire, link))
}

/// Each report a connection's statistics take, ending with the connection's final one.
fn reports(statistics: watch::Receiver<SocketStatistics>) -> impl Stream<Item = SocketStatistics> + Unpin {
	Box::pin(futures::stream::unfold(statistics, |mut statistics| async move {
		// Yields a report sent just before the connection ended, then the end.
		statistics.changed().await.ok()?;
		let report = statistics.borrow_and_update().clone();
		Some((report, statistics))
	}))
}

/// Run `serve`, which owns the socket and drops it, then wait for `tracking` to apply the
/// connection's last report, so an embedder that drops its stats guard once this returns
/// has every report counted.
pub(crate) async fn settled<T>(tracking: tokio::task::JoinHandle<()>, serve: impl Future<Output = T>) -> T {
	let result = serve.await;
	// The task only copies counters, so it ends with the connection and cannot fail.
	let _ = tracking.await;
	result
}

async fn record(mut reports: impl Stream<Item = SocketStatistics> + Unpin, wire: Wire, link: Link) {
	let mut logged = SocketStatistics::default();
	let mut last = None;
	while let Some(stats) = reports.next().await {
		wire.set_sent_bytes(srt_bytes(stats.tx_all_bytes, stats.tx_all_packets));
		wire.set_received_bytes(srt_bytes(stats.rx_all_bytes, stats.rx_all_packets));
		// What SRT sent again, having found it lost, the way QUIC counts its lost bytes.
		wire.set_lost_bytes(srt_bytes(stats.tx_retransmit_bytes, stats.tx_retransmit_data));
		if stats.elapsed_time.saturating_sub(logged.elapsed_time) >= HEALTH_INTERVAL {
			link.log(Health::between(link.direction, &logged, &stats));
			logged = stats.clone();
		}
		last = Some(stats);
	}
	if let Some(last) = last.filter(|last| *last != logged) {
		link.log(Health::between(link.direction, &logged, &last));
	}
}

/// An SRT server that yields each incoming connection's pending request as a
/// [`Request`].
///
/// Build it with [`bind`](Self::bind), then loop on [`accept`](Self::accept).
/// Each [`Request`] is produced before the SRT handshake is finalized, so the
/// caller can authorize (and pick the broadcast path) before any media flows.
pub struct Server {
	listener: Listener,
	/// The configured SRT receive latency, reused as the egress delay (at least a
	/// second) on each [`Play`] (see [`crate::ts::Subscriber::new`]).
	latency: Duration,
}

impl Server {
	/// Bind an SRT listener on `addr` (SRT has no well-known port; 9000 is common), as
	/// `config` says.
	pub async fn bind(addr: SocketAddr, config: Config) -> Result<Self> {
		let Config { latency } = config;
		let listener = Listener::bind(addr, options(latency)).await?;
		Ok(Self { listener, latency })
	}

	/// The address the listener is bound to, with any `:0` port resolved.
	pub fn local_addr(&self) -> SocketAddr {
		self.listener.local_addr()
	}

	/// Wait for the next connection that wants to publish or play.
	///
	/// Connections whose stream id can't be routed (no usable resource name) are
	/// rejected internally and skipped, so every [`Request`] returned is
	/// actionable. Returns `None` only if the listener stops accepting (it
	/// currently never does).
	pub async fn accept(&mut self) -> Option<Request> {
		while let Some(request) = self.listener.accept().await {
			let peer = request.remote();
			let Some((resource, mode)) = parse_stream_id(request.stream_id()) else {
				tracing::warn!(%peer, stream_id = ?request.stream_id(), "rejecting SRT: no usable stream id");
				reject_log(request, Reject::BadRequest, peer);
				continue;
			};

			let stream_id = request.stream_id().map(str::to_string);
			let pending = Pending {
				request,
				resource,
				stream_id,
				peer,
				latency: self.latency,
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
	/// The resource name to route on: the stream id's `r=` value, or the raw
	/// stream id when it carries no access-control list.
	resource: String,
	/// The raw stream id string, if any. Exposed so an embedder can parse its own
	/// fields out of it (e.g. a token in `u=` or a custom key).
	stream_id: Option<String>,
	peer: SocketAddr,
	/// The SRT receive latency, reused as the egress delay (at least a second) on a play.
	latency: Duration,
}

impl Pending {
	/// Complete the handshake, encrypting with `passphrase` when there is one, for a connection
	/// that carries media `direction` from here. kodecs-srt refuses a caller whose encryption does
	/// not match with libsrt's reason, and this fails with [`Error::Encrypted`] for keys sent
	/// without a passphrase, or [`ConnectionRefused`](std::io::ErrorKind::ConnectionRefused)
	/// around the reason otherwise.
	async fn accept(self, passphrase: Option<&Passphrase>, direction: MediaDirection) -> Result<Connection> {
		let keys = passphrase.map(|passphrase| passphrase.key_settings(direction));
		match self.request.accept(keys).await? {
			Ok(connection) => Ok(connection),
			Err(RejectReason::Core(CoreRejectReason::Unsecure)) if passphrase.is_none() => Err(Error::Encrypted),
			Err(reason) => {
				let refused = ConnectionReject::Rejecting(reason);
				Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, refused).into())
			}
		}
	}
}

/// What an accepted SRT connection wants: to contribute media ([`Publish`]) or to
/// view it ([`Play`]).
///
/// Yielded by [`Server::accept`], classified by the stream id's `m=` mode.
/// Inspect [`resource`](Self::resource) / [`stream_id`](Self::stream_id), then
/// match to authorize the right direction. Dropping it without accepting or
/// rejecting drops the connection.
#[non_exhaustive]
pub enum Request {
	/// A client pushing media in (OBS, ffmpeg). Ingest it with [`Publish::accept`].
	Publish(Publish),
	/// A client pulling media out (VLC, ffmpeg) with `m=request`. Serve it with [`Play::accept`].
	Play(Play),
}

impl Request {
	/// The resource name to route on: the stream id's `r=` value, or the raw
	/// stream id when it carries no access-control list.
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
}

/// A pending SRT publish (contribution), waiting on the caller to authorize it.
///
/// Inspect [`resource`](Self::resource) / [`stream_id`](Self::stream_id), then
/// either [`accept`](Self::accept) the publish into an origin at a chosen
/// broadcast path or [`reject`](Self::reject) it. Dropping it without either
/// drops the connection.
pub struct Publish(Pending);

impl Publish {
	/// The resource name to route on (the stream id's `r=` value, or the raw
	/// stream id).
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

	/// Accept the publish: announce the [`Import`]'s broadcast in its publisher and pump the
	/// connection's MPEG-TS into it, published as its ingest says, until the client disconnects.
	///
	/// The publisher is whatever the caller wants the media published into (e.g. a
	/// relay's shared origin, optionally scoped per the authenticated token). This
	/// future resolves when the connection ends, so callers usually run it on its
	/// own task.
	///
	/// Once the stream ends, the finished broadcast stays up for the ingest's
	/// [linger](moq_mux::Ingest::linger), and the future resolves after that. Dropping the
	/// future ends the linger early. A socket or demux error closes the broadcast at once.
	///
	/// The ingest's max age is unrelated to the SRT receive latency [`Server::bind`]
	/// negotiates, which is a transport buffer on this hop.
	pub async fn accept(self, import: Import<'_>) -> Result<()> {
		let Import {
			publisher,
			broadcast,
			ingest,
			program,
			wire,
			passphrase,
		} = import;
		let peer = self.0.peer;
		let socket = self.0.accept(passphrase.as_ref(), MediaDirection::Receive).await?;
		let latency = socket.settings().recv_tsbpd_latency;
		let encrypted = passphrase.is_some();
		tracing::info!(%peer, path = %broadcast, ?latency, encrypted, "SRT publish accepted");
		let tracking = track(&socket, wire, MediaDirection::Receive);
		settled(
			tracking,
			serve_publish(publisher, broadcast.as_str(), socket, &ingest, program),
		)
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

/// A pending SRT play (egress, `m=request`), waiting on the caller to authorize it.
///
/// The viewing counterpart of [`Publish`]: inspect [`resource`](Self::resource) /
/// [`stream_id`](Self::stream_id), then [`accept`](Self::accept) to serve a
/// broadcast from an origin down to the caller, or [`reject`](Self::reject) it.
/// Dropping it without either drops the connection.
pub struct Play(Pending);

impl Play {
	/// The resource name to route on (the stream id's `r=` value, or the raw
	/// stream id).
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

	/// Accept the play: resolve the [`Export`]'s broadcast in its subscriber, re-mux
	/// it to MPEG-TS, and stream it down to the caller until either side ends.
	///
	/// Waits for the broadcast to be announced (so a caller may connect before the
	/// publisher), cancelling cleanly if the caller disconnects first. This future
	/// resolves when playback ends, so callers usually run it on its own task.
	pub async fn accept(self, export: Export<'_>) -> Result<()> {
		let (peer, latency) = (self.0.peer, self.0.latency);
		let socket = self.0.accept(export.passphrase.as_ref(), MediaDirection::Send).await?;
		let tracking = track(&socket, export.wire.clone(), MediaDirection::Send);
		let send_latency = socket.settings().send_tsbpd_latency;
		let encrypted = export.passphrase.is_some();
		tracing::info!(%peer, path = %export.broadcast, ?send_latency, encrypted, "SRT play accepted");
		let options = crate::ts::Options {
			latency,
			follow: export.follow,
			stitch: export.stitch,
		};
		settled(
			tracking,
			serve_subscribe(export.subscriber, export.broadcast.as_str(), socket, options),
		)
		.await
	}

	/// Reject the play with a verdict the client can distinguish on the wire.
	///
	/// As with a publish, the listener sends it even if the [`Server`] has since been dropped.
	pub async fn reject(self, reason: Reject) -> Result<()> {
		Ok(self.0.request.reject(reason.reason())?)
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
	/// more than one.
	pub program: Option<Program>,
	/// Where the connection's wire bytes are counted, which an embedder registers a clone of
	/// with [`stats::Session::wire`](moq_net::stats::Session::wire) before accepting, and holds the
	/// guard it returns until the accepting future resolves, since dropping it ends the registration.
	/// It holds SRT packet bytes, headers and retransmits included, without IP and UDP.
	pub wire: Wire,
	/// The passphrase the connection encrypts with, or `None` (the default) for plaintext.
	/// A caller whose encryption does not match is refused during the handshake.
	pub passphrase: Option<Passphrase>,
}

impl<'a> Import<'a> {
	/// Publish into `publisher` under `broadcast` with the default [`Ingest`](moq_mux::Ingest),
	/// refusing a multiplex.
	pub fn new(publisher: &'a origin::Producer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			publisher,
			broadcast: broadcast.into(),
			ingest: moq_mux::Ingest::default(),
			program: None,
			wire: Wire::new(),
			passphrase: None,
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
	/// Where the connection's wire bytes are counted, which an embedder registers a clone of
	/// with [`stats::Session::wire`](moq_net::stats::Session::wire) before accepting, and holds the
	/// guard it returns until the accepting future resolves, since dropping it ends the registration.
	/// It holds SRT packet bytes, headers and retransmits included, without IP and UDP.
	pub wire: Wire,
	/// The passphrase the connection encrypts with, or `None` (the default) for plaintext.
	/// A caller whose encryption does not match is refused during the handshake.
	pub passphrase: Option<Passphrase>,
}

impl<'a> Export<'a> {
	/// Send `broadcast` from `subscriber`, ending the stream when its publisher does.
	pub fn new(subscriber: &'a origin::Consumer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			subscriber,
			broadcast: broadcast.into(),
			follow: Duration::ZERO,
			stitch: false,
			wire: Wire::new(),
			passphrase: None,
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

/// Pump one accepted SRT socket's MPEG-TS payload into the origin (`m=publish`), publishing
/// `program` of a multiplex.
pub(crate) async fn serve_publish(
	origin: &origin::Producer,
	path: &str,
	mut socket: Connection,
	ingest: &moq_mux::Ingest,
	program: Option<Program>,
) -> Result<()> {
	let mut publisher = crate::ts::Publisher::new(origin, path, ingest.catalog(), program)?;

	// Run the read/feed loop so an error surfaces here instead of unwinding past
	// the publisher, which would drop it (and its tracks) with a bare Error::Dropped.
	let result: Result<()> = async {
		while let Some((_instant, bytes)) = socket.recv().await {
			publisher.feed(bytes)?;
		}
		Ok(())
	}
	.await;

	match result {
		// The stream ended: serve the finished broadcasts for the linger, so a subscriber
		// that arrives after the end still gets the tail. The connection ends the same way for
		// a shutdown and a peer gone silent, so both count as clean here; the media up to that
		// point is complete either way.
		Ok(()) => {
			drop(socket);
			let linger = ingest.linger;
			let publisher = publisher.finish(linger)?;
			tracing::info!(%path, ?linger, "SRT ingest ended, serving the finished broadcast");
			publisher.wait().await;
			Ok(())
		}
		// The socket or demux failed: returning drops the publisher's tracks unfinished.
		Err(err) => Err(err),
	}
}

/// Mux the requested broadcast back to MPEG-TS and stream it to the SRT caller
/// (`m=request`).
///
/// Waits for the broadcast to be announced (so a caller may connect before the
/// publisher), then sends the muxer's paced runs as SRT messages of at most
/// [`SRT_PAYLOAD`] bytes. Returns once the broadcast ends or the caller disconnects.
pub(crate) async fn serve_subscribe(
	origin: &origin::Consumer,
	path: &str,
	mut socket: Connection,
	options: crate::ts::Options,
) -> Result<()> {
	// Resolve the broadcast, but watch the socket while we wait: following it
	// parks forever for a stream that is never published, and nothing else polls the
	// socket during that wait, so without this a caller who requests a non-existent
	// stream (or hangs up before it starts) would leak this task and its socket.
	let subscriber = tokio::select! {
		biased;
		_ = wait_closed(&mut socket) => {
			tracing::debug!(%path, "SRT subscribe closed before its broadcast was available");
			return Ok(());
		}
		subscriber = crate::ts::Subscriber::new(origin, path, options) => subscriber?,
	};

	let Some(mut subscriber) = subscriber else {
		tracing::debug!(%path, "SRT subscribe for an unroutable broadcast");
		return Ok(());
	};

	let mut egress = Egress::default();
	loop {
		// Keep watching the socket: a follow can hold `next` for as long as it is set, and
		// nothing is sent meanwhile, so a caller who hangs up would otherwise hold the task.
		let next = tokio::select! {
			biased;
			_ = wait_closed(&mut socket) => {
				tracing::debug!(%path, "SRT subscribe closed by the caller");
				return Ok(());
			}
			next = subscriber.next() => next?,
		};
		let Some(frame) = next else {
			break;
		};
		// Sample the muxer's generation alongside the frame it describes, so a new
		// program clock re-anchors the pacing rather than mapping the new timeline
		// through the old anchor. A late payload keeps its past instant, so TSBPD still sees its
		// spacing from its neighbors.
		for (at, payload) in egress.push(&frame, subscriber.discontinuity(), moq_net::clock::Instant::now()) {
			socket.send(at, payload).await?;
		}
	}

	// Dropping the socket closes it once the payloads are delivered.
	drop(socket);

	Ok(())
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

/// Resolve once the SRT caller hangs up (a clean close or an error), draining and
/// ignoring any unexpected inbound packets. A subscribe caller normally sends
/// nothing, so this is purely a disconnect signal to race against waiting on the broadcast.
async fn wait_closed(socket: &mut Connection) {
	while socket.recv().await.is_some() {}
}

/// Parse an SRT stream id into its resource name and connection mode.
///
/// Prefers the standard `#!::r=<resource>,m=<mode>` form, then falls back to the
/// raw stream-id string (always treated as publish). Returns `None` when there's
/// nothing usable to route on.
fn parse_stream_id(stream_id: Option<&str>) -> Option<(String, ConnectionMode)> {
	let raw = stream_id?.trim();

	// Standard SRT access-control form: `#!::r=<resource>,m=<mode>,...`. Absent
	// `m=` defaults to publish, matching a bare stream id and OBS-style ingest.
	let mut resource = None;
	let mut mode = ConnectionMode::Publish;
	if let Ok(acl) = raw.parse::<AccessControlList>() {
		for entry in acl.0 {
			match StandardAccessControlEntry::try_from(entry) {
				Ok(StandardAccessControlEntry::ResourceName(name)) if !name.is_empty() => resource = Some(name),
				Ok(StandardAccessControlEntry::Mode(m)) => mode = m,
				_ => {}
			}
		}
	}

	// Fall back to the raw stream id (e.g. OBS-style `app/key`), but never to an
	// unparsed `#!::` control string.
	let name = match resource {
		Some(name) => name,
		None if raw.is_empty() || raw.starts_with("#!::") => return None,
		None => raw.to_string(),
	};

	Some((name, mode))
}

#[cfg(test)]
mod tests {

	use super::*;
	use bytes::Bytes;
	use kodecs_srt::options::KeySize;
	use std::time::Duration;

	/// Dial `addr` with `stream_id` as the gateway's own client does.
	async fn call(addr: SocketAddr, stream_id: &str, latency: Duration) -> Connection {
		crate::srt::call(addr, stream_id.parse().unwrap(), options(latency))
			.await
			.unwrap()
	}

	/// kodecs-srt's default sender buffer holds libsrt's 8192 packets, which a large keyframe
	/// needs (see the burst test below).
	#[test]
	fn the_sender_buffer_holds_libsrts_window() {
		assert!(options(DEFAULT_LATENCY).sender.buffer_size.0 >= 8192 * SRT_PAYLOAD as u64);
	}

	/// Regression: a 32-packet sender buffer, srt-tokio's and kodecs-srt 0.1's default, evicts unsent packets
	/// once a burst overflows it, wedging the connection within the first few messages.
	#[tokio::test]
	async fn accepted_socket_sends_a_burst_larger_than_the_default_buffer() {
		kio::clock::host_time(); // real SRT sockets
		// TSBPD holds every payload for the negotiated latency before releasing it, so
		// ask for a short one: this asserts buffering, not delay.
		let mut server = Server::bind(
			"127.0.0.1:0".parse().unwrap(),
			Config {
				latency: Duration::from_millis(50),
			},
		)
		.await
		.unwrap();
		let addr = server.local_addr();
		let caller = tokio::spawn(call(addr, "#!::r=buffer-test,m=request", Duration::from_millis(50)));

		let request = server.accept().await.expect("an SRT request");
		let Request::Play(play) = request else {
			panic!("m=request must create a play request");
		};
		let mut sender = play.0.request.accept(None).await.unwrap().unwrap();
		let mut receiver = caller.await.unwrap();

		// Several times the 32-packet default, which stalls before the tenth message. Keep it
		// well under the ~1000 packets the sender paces out per second while its send buffer
		// ages: past that, SRT drops the tail of the burst as too late and never retransmits
		// it, which is a property of the burst size rather than of the buffer under test.
		const MESSAGES: usize = 128;
		for sequence in 0..MESSAGES {
			sender
				.send(kio::clock::now(), Bytes::copy_from_slice(&sequence.to_be_bytes()))
				.await
				.unwrap();
		}

		for sequence in 0..MESSAGES {
			let (_, payload) = kio::clock::timeout(Duration::from_secs(3), receiver.recv())
				.await
				.expect("SRT sender stalled after its small default buffer overflowed")
				.expect("SRT sender closed before the burst finished");
			assert_eq!(payload.as_ref(), sequence.to_be_bytes());
		}
	}

	/// A report counting `packets` packets of `payload` SRT payload bytes each, the way
	/// kodecs-srt does: IPv4, UDP, and SRT headers included, one of them sent twice.
	fn report(packets: u64, payload: u64) -> SocketStatistics {
		let mut stats = SocketStatistics::default();
		stats.tx_all_packets = packets;
		stats.tx_all_bytes = packets * (payload + 44);
		stats.rx_all_packets = 2 * packets;
		stats.rx_all_bytes = 2 * packets * (payload + 44);
		stats.tx_retransmit_data = 1;
		stats.tx_retransmit_bytes = payload + 44;
		stats
	}

	/// A link carrying media `direction` at a test latency.
	fn link(direction: MediaDirection) -> Link {
		Link {
			peer: "127.0.0.1:9000".parse().unwrap(),
			direction,
			latency: LATENCY,
		}
	}

	/// Each report replaces the last, a count short of its own headers never underflows, and the
	/// final report stays after the stream ends.
	#[tokio::test]
	async fn wire_counts_srt_packets_without_ip_and_udp() {
		let wire = Wire::new();
		let mut short = SocketStatistics::default();
		short.tx_all_bytes = 10;
		short.tx_all_packets = 1;
		let reports = [report(2, 1316), short];
		record(futures::stream::iter(reports), wire.clone(), link(MediaDirection::Send)).await;
		assert_eq!((wire.sent_bytes(), wire.received_bytes(), wire.lost_bytes()), (0, 0, 0));

		let reports = [report(2, 1316), report(3, 1316)];
		record(futures::stream::iter(reports), wire.clone(), link(MediaDirection::Send)).await;
		// 16 bytes of SRT header per packet, and nothing of IP or UDP.
		assert_eq!(wire.sent_bytes(), 3 * (1316 + 16));
		assert_eq!(wire.received_bytes(), 6 * (1316 + 16));
		// A retransmission's bytes are the lost part of what was sent.
		assert_eq!(wire.lost_bytes(), 1316 + 16);
	}

	/// A report `secs` into a connection that has found `lost` gaps so far.
	fn gaps_at(secs: u64, lost: u64) -> SocketStatistics {
		let mut stats = SocketStatistics::default();
		stats.elapsed_time = Duration::from_secs(secs);
		stats.rx_loss_data = lost;
		stats
	}

	/// A connection logs its health once an interval has passed since the last line, counting
	/// since that line, and once more for what is left when it ends.
	#[tokio::test]
	#[tracing_test::traced_test]
	async fn health_is_logged_per_interval_and_at_the_end() {
		let reports = [1, 5, 6, 9, 10, 11]
			.into_iter()
			.zip([1, 3, 4, 4, 7, 9])
			.map(|(secs, lost)| gaps_at(secs, lost));
		record(
			futures::stream::iter(reports),
			Wire::new(),
			link(MediaDirection::Receive),
		)
		.await;
		logs_assert(|lines| {
			let lost: Vec<&str> = lines
				.iter()
				.filter(|line| line.contains("SRT link health"))
				.filter_map(|line| line.split(" lost=").nth(1)?.split(' ').next())
				.collect();
			match lost[..] {
				["3", "4", "2"] => Ok(()),
				_ => Err(format!("expected lines losing 3, 4, then 2, got {lost:?}")),
			}
		});
	}

	/// A play's connection counts at least the SRT packets of the payload it sent.
	/// kodecs-srt's own data-only counters give the ground truth: payload plus a 16 byte SRT
	/// header per packet, retransmits included, once the 28 byte IP and UDP estimate is gone.
	#[tokio::test]
	async fn wire_covers_the_payload_a_connection_carried() {
		kio::clock::host_time(); // real SRT sockets
		const MESSAGES: u64 = 64;
		const PAYLOAD: u64 = SRT_PAYLOAD as u64;
		let mut server = Server::bind(
			"127.0.0.1:0".parse().unwrap(),
			Config {
				latency: Duration::from_millis(50),
			},
		)
		.await
		.unwrap();
		let addr = server.local_addr();
		let caller = tokio::spawn(call(addr, "#!::r=wire-test,m=request", Duration::from_millis(50)));
		let Some(Request::Play(play)) = server.accept().await else {
			panic!("m=request must create a play request");
		};
		let mut sender = play.0.request.accept(None).await.unwrap().unwrap();
		let mut receiver = caller.await.unwrap();

		let (sent, received) = (Wire::new(), Wire::new());
		let tracking = [
			track(&sender, sent.clone(), MediaDirection::Send),
			track(&receiver, received.clone(), MediaDirection::Receive),
		];
		let mut sender_reports = sender.statistics();
		let mut receiver_reports = receiver.statistics();
		for _ in 0..MESSAGES {
			sender
				.send(kio::clock::now(), Bytes::from(vec![7; SRT_PAYLOAD]))
				.await
				.unwrap();
		}
		for _ in 0..MESSAGES {
			kio::clock::timeout(Duration::from_secs(3), receiver.recv())
				.await
				.expect("the receiver stalled")
				.expect("the sender closed early");
		}

		// Wait for a report that has seen every data packet. A tracker holds it, or a later one,
		// by the time its stream ends.
		let report = kio::clock::timeout(
			Duration::from_secs(10),
			sender_reports.wait_for(|stats| stats.tx_unique_data >= MESSAGES),
		)
		.await
		.expect("the sender never reported its data")
		.expect("the sender's connection ended")
		.clone();
		// A late ACK under load makes SRT retransmit even on loopback, and the data counters count
		// every copy, so each packet sent carries the payload and its SRT header.
		assert_eq!(report.tx_unique_data, MESSAGES);
		assert_eq!(
			srt_bytes(report.tx_bytes, report.tx_data),
			report.tx_data * (PAYLOAD + 16)
		);
		// The receiver counts the packets it got on its own.
		// A packet that fills a gap counts as retransmitted rather than unique.
		let report = kio::clock::timeout(
			Duration::from_secs(10),
			receiver_reports.wait_for(|stats| stats.rx_unique_data + stats.rx_retransmit_data >= MESSAGES),
		)
		.await
		.expect("the receiver never reported its data")
		.expect("the receiver's connection ended")
		.clone();
		assert_eq!(
			srt_bytes(report.rx_bytes, report.rx_data),
			report.rx_data * (PAYLOAD + 16)
		);

		drop((sender, receiver));
		for task in tracking {
			task.await.unwrap();
		}
		assert!(
			sent.sent_bytes() >= MESSAGES * (PAYLOAD + 16),
			"sent {} for {MESSAGES} packets of {PAYLOAD} bytes",
			sent.sent_bytes()
		);
		assert!(received.received_bytes() >= MESSAGES * (PAYLOAD + 16));
		// The receiver answers with control packets alone.
		assert!(sent.received_bytes() < sent.sent_bytes());
	}

	/// A play's two ends at `latency`, its sender's packets crossing a shaper that holds them to
	/// `rate`, with the server that accepted it.
	async fn shaped_play(
		latency: Duration,
		rate: moq_shaper::Rate,
	) -> (Server, Connection, Connection, moq_shaper::Shaper) {
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency })
			.await
			.unwrap();
		let shaper = moq_shaper::Shaper::bind(moq_shaper::Config {
			bind: "127.0.0.1:0".parse().unwrap(),
			target: server.local_addr(),
			seed: 1,
			up: moq_shaper::Profile::default(),
			down: moq_shaper::Profile {
				rate: Some(rate),
				..Default::default()
			},
		})
		.await
		.unwrap();
		let caller = tokio::spawn(call(shaper.addr(), "#!::r=health,m=request", latency));
		let Some(Request::Play(play)) = server.accept().await else {
			panic!("m=request must create a play request");
		};
		let sender = play.0.request.accept(None).await.unwrap().unwrap();
		(server, sender, caller.await.unwrap(), shaper)
	}

	/// Send `messages` packets at once into the shaper's queue, and wait for it to overflow.
	async fn overflow(sender: &mut Connection, shaper: &moq_shaper::Shaper, messages: usize) {
		let burst = shaper.burst(moq_shaper::ingress::Direction::Down).unwrap();
		for _ in 0..messages {
			sender
				.send(kio::clock::now(), Bytes::from(vec![7; SRT_PAYLOAD]))
				.await
				.unwrap();
		}
		kio::clock::timeout(Duration::from_secs(10), burst.completed())
			.await
			.expect("the shaper's queue never filled")
			.unwrap();
		assert!(shaper.stats().down.overflowed > 0, "the shaper dropped nothing");
	}

	/// The first report from `reports` that `ready` accepts, as `direction`'s health so far.
	async fn health_once(
		direction: MediaDirection,
		mut reports: watch::Receiver<SocketStatistics>,
		ready: impl FnMut(&SocketStatistics) -> bool,
	) -> Health {
		let report = kio::clock::timeout(Duration::from_secs(10), reports.wait_for(ready))
			.await
			.expect("no report got there")
			.expect("the connection ended first")
			.clone();
		Health::between(direction, &SocketStatistics::default(), &report)
	}

	/// With a latency long enough to repair an overflowed queue, both ends count the losses and
	/// retransmissions, the sender's wire counts the bytes it lost, and nothing plays late.
	#[tokio::test]
	async fn a_long_latency_repairs_what_a_full_queue_dropped() {
		kio::clock::host_time(); // real SRT sockets
		const MESSAGES: usize = 200;
		let rate = moq_shaper::Rate {
			bits_per_second: 20_000_000,
			burst: 16_000,
			queue: Duration::from_millis(10),
		};
		let (_server, mut sender, mut receiver, shaper) = shaped_play(Duration::from_secs(1), rate).await;
		let wire = Wire::new();
		let tracking = track(&sender, wire.clone(), MediaDirection::Send);
		overflow(&mut sender, &shaper, MESSAGES).await;
		for _ in 0..MESSAGES {
			kio::clock::timeout(Duration::from_secs(3), receiver.recv())
				.await
				.expect("the receiver stalled")
				.expect("the sender closed early");
		}

		let received = health_once(MediaDirection::Receive, receiver.statistics(), |stats| {
			stats.rx_unique_data + stats.rx_retransmit_data >= MESSAGES as u64
		})
		.await;
		assert!(received.lost > 0 && received.retransmitted > 0, "{received:?}");
		assert!(received.rtt.is_some(), "the receiver measured no round trip");
		assert_eq!(received.too_late, 0);
		let sent = health_once(MediaDirection::Send, sender.statistics(), |stats| {
			stats.tx_retransmit_data > 0
		})
		.await;
		assert!(sent.lost > 0 && sent.rtt.is_some(), "{sent:?}");
		assert_eq!(sent.too_late, 0);

		drop((sender, receiver));
		tracking.await.unwrap();
		assert!(wire.lost_bytes() > 0 && wire.lost_bytes() < wire.sent_bytes());
	}

	/// A short latency behind a link far slower than the media cannot repair what the queue
	/// dropped in time, so the receiver gives packets up as too late to play.
	#[tokio::test]
	async fn a_short_latency_behind_a_slow_link_gives_packets_up() {
		kio::clock::host_time(); // real SRT sockets
		let rate = moq_shaper::Rate {
			bits_per_second: 1_000_000,
			burst: 4_000,
			queue: Duration::from_millis(10),
		};
		let (_server, mut sender, mut receiver, shaper) = shaped_play(LATENCY, rate).await;
		let reports = receiver.statistics();
		// A receiver counts what it gives up only as it plays out.
		let playout = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
		overflow(&mut sender, &shaper, 200).await;

		let received = health_once(MediaDirection::Receive, reports, |stats| stats.rx_dropped_data > 0).await;
		assert!(received.too_late > 0 && received.lost > 0, "{received:?}");
		playout.abort();
	}

	/// One muxer frame of `payload` bytes at `micros` of media time.
	fn frame(micros: u64, payload: &[u8]) -> Frame {
		Frame::new(
			moq_net::Timestamp::from_micros(micros).unwrap(),
			Bytes::copy_from_slice(payload),
		)
	}

	/// A reordered (B-frame) timestamp arrives on the same generation, so it must be
	/// clamped to the first packet rather than re-anchored: treating every backwards
	/// step as a rewind would drag the whole stream onto the reorder's instant.
	#[test]
	fn a_reorder_is_not_a_rewind() {
		let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let mut egress = Egress::default();

		let first = egress.push(&frame(1_400_000, &[1; SRT_PAYLOAD]), 0, start);
		let edge = egress.push(
			&frame(1_483_000, &[2; SRT_PAYLOAD]),
			0,
			start.saturating_add(Duration::from_millis(1)),
		);
		let reorder = egress.push(
			&frame(1_442_000, &[3; SRT_PAYLOAD]),
			0,
			start.saturating_add(Duration::from_millis(2)),
		);

		assert_eq!(first[0].0, start, "the first payload anchors the connection");
		assert_eq!(
			edge[0].0,
			start.saturating_add(Duration::from_millis(1)),
			"the live edge re-anchors"
		);
		assert_eq!(reorder[0].0, first[0].0, "the reorder is clamped, not re-anchored");
	}

	/// The 33-bit PTS wrap lives in the TS packets the muxer writes, not in the media
	/// timestamps it stamps its frames with, so it never bumps the generation counter
	/// and pacing runs straight through it.
	#[test]
	fn the_33_bit_wrap_is_not_a_rewind() {
		// 2^33 ticks of the 90 kHz TS clock, in microseconds: where a PTS wraps.
		const WRAP: u64 = (1u64 << 33) * 100 / 9;
		let start = moq_net::clock::Instant::now();
		let mut egress = Egress::default();

		let before = egress.push(&frame(WRAP - 25_000, &[1; SRT_PAYLOAD]), 0, start);
		let after = egress.push(
			&frame(WRAP + 25_000, &[2; SRT_PAYLOAD]),
			0,
			start.saturating_add(Duration::from_millis(50)),
		);

		assert_eq!(before[0].0, start);
		assert_eq!(
			after[0].0,
			start.saturating_add(Duration::from_millis(50)),
			"the wrap paces like any other 50ms step"
		);
	}

	/// Regression for the SRT half of #2833: a new program clock can start earlier than the
	/// old one (a switch to another publisher identity starts its timeline over), so an
	/// egress that keeps its old anchor maps the whole new span into the past, where the
	/// first-packet floor collapses it onto one instant. The receiver then sees the program
	/// stop until the media climbs back to where it left off, then the accumulated backlog
	/// arrive at once.
	#[test]
	fn a_new_clock_re_anchors_the_pacing() {
		const SLOT: Duration = Duration::from_millis(25);
		let start = moq_net::clock::Instant::now();
		let mut egress = Egress::default();

		// Ten minutes into the program, on the muxer's 25ms grid.
		let first = egress.push(&frame(600_000_000, &[1; SRT_PAYLOAD]), 0, start);
		let second = egress.push(&frame(600_025_000, &[1; SRT_PAYLOAD]), 0, start.saturating_add(SLOT));
		assert_eq!(first[0].0, start, "the first payload anchors the connection");
		assert_eq!(second[0].0, start.saturating_add(SLOT));

		// The program switches to an identity whose timeline starts at zero.
		let mut now = start.saturating_add(2 * SLOT);
		let switched = egress.push(&frame(0, &[2; SRT_PAYLOAD]), 1, now);
		assert_eq!(switched[0].0, now, "the new generation becomes the live edge");

		// The grid slots that follow pace off the new anchor. Against the old one every
		// one of them is ten minutes in the past and clamps to `start`, so the receiver
		// gets the next ten minutes of program under a single timestamp.
		for slot in 1..=8u64 {
			now = now.saturating_add(SLOT);
			let chunks = egress.push(&frame(slot * 25_000, &[3; SRT_PAYLOAD]), 1, now);
			assert_eq!(chunks[0].0, now, "slot {slot} paces off the new anchor");
		}
	}

	/// Each run leaves with its own timestamp, even when shorter than an SRT payload.
	#[test]
	fn short_runs_leave_immediately_with_their_own_timestamp() {
		const SLOT: Duration = Duration::from_millis(25);
		let start = moq_net::clock::Instant::now();
		let mut egress = Egress::default();

		let clock = egress.push(&frame(600_000_000, &[1; 188]), 0, start);
		assert_eq!(clock, [(start, Bytes::from_static(&[1; 188]))]);

		let next = start.saturating_add(SLOT);
		let catch_up = egress.push(&frame(600_025_000, &[2; SRT_PAYLOAD + 188]), 0, next);
		assert_eq!(
			catch_up,
			[
				(next, Bytes::from_static(&[2; SRT_PAYLOAD])),
				(next, Bytes::from_static(&[2; 188]))
			]
		);

		let switched = egress.push(&frame(0, &[3; 188]), 1, next);
		assert_eq!(switched, [(next, Bytes::from_static(&[3; 188]))]);
	}

	/// End to end over a real SRT receiver: a publisher that declares a marker after
	/// ten minutes must keep the program flowing, with the new generation stamped at
	/// the wall clock it was muxed at rather than back at the connection's first packet.
	///
	/// The receiver's TSBPD releases each message at the origin instant the sender
	/// stamped, so what it observes is exactly the pacing decision under test: with a
	/// stale anchor the new generation carries the first packet's timestamp, which is
	/// already a latency in the past by the time it is sent, so it is released at once
	/// (or dropped as too late) instead of on the media clock.
	#[tokio::test]
	async fn a_publisher_marker_keeps_an_srt_receiver_playing() {
		use moq_mux::catalog::hang::Wire as MuxContainer;
		use moq_mux::container::{Producer, ts};
		use moq_net::Timestamp;

		kio::clock::host_time(); // real SRT sockets

		// Short enough to keep the test quick, long enough that the release instants
		// either side of the marker are separated by more than clock noise.
		const LATENCY: Duration = Duration::from_millis(300);
		// Ten minutes in, the span from the evidence on #2833.
		const OFFSET: u64 = 600_000_000;

		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let route = origin
			.route("marker", moq_net::origin::RouteOptions::default())
			.unwrap();
		let broadcast = route.broadcast();
		let mut catalog = moq_mux::catalog::Producer::new(
			&mut broadcast.clone(),
			moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<ts::Ext>::default()),
		)
		.unwrap();
		let track = broadcast
			.create_track(
				broadcast.unique_name(".aac"),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		{
			let mut guard = catalog.modify(None).unwrap();
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
			config.description = Some(Bytes::from_static(&[0x11, 0x90]));
			config.container = hang::catalog::Container::Legacy;
			guard.audio.renditions.insert(track.name().to_string(), config);
		}
		let mut producer = Producer::new(track, MuxContainer::legacy(moq_mux::container::Kind::Audio));

		// 100ms audio frames in one-second groups.
		fn write(producer: &mut Producer<MuxContainer>, count: u64, offset: u64) {
			for i in 0..count {
				producer
					.write(
						Frame::new(
							Timestamp::from_micros(offset + i * 100_000).unwrap(),
							Bytes::from_iter((0..180u16).map(|b| (b ^ i as u16) as u8)),
						)
						.with_keyframe(i % 10 == 0),
					)
					.unwrap();
				if i % 10 == 9 {
					producer.cut(None).unwrap();
				}
			}
		}

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
			.await
			.unwrap();
		let addr = server.local_addr();
		let caller = tokio::spawn(call(addr, "#!::r=marker,m=request", LATENCY));

		let Request::Play(play) = server.accept().await.expect("an SRT request") else {
			panic!("m=request must create a play request");
		};
		let consumer = origin.consume();
		let egress = tokio::spawn(async move {
			play.accept(Export::new(&consumer, moq_net::Path::from_static("marker")))
				.await
		});
		let mut receiver = caller.await.unwrap();

		// Three seconds of program, then wait until the receiver is actually playing it
		// so the marker lands a real wall-clock distance after the first packet.
		write(&mut producer, 30, OFFSET);
		let mut received = Vec::new();
		let first = kio::clock::timeout(Duration::from_secs(10), receiver.recv())
			.await
			.expect("the first payload never arrived")
			.expect("the SRT egress closed early");
		received.push(first);

		// The publisher declares a break and continues forward, with half a second written at
		// once: a longer burst would leave the marker's group stale before the egress reads it.
		producer.discontinuity().unwrap();
		write(&mut producer, 5, OFFSET + 3_000_000);

		// Drain until the muxer flags the break, which it does exactly once, on the new
		// generation's leading clock packet.
		let boundary = loop {
			let payload = kio::clock::timeout(Duration::from_secs(10), receiver.recv())
				.await
				.expect("the resumed generation never arrived")
				.expect("the SRT egress closed before the marker");
			received.push(payload);
			if let Some(index) = received.iter().position(|(_, payload)| flags_a_break(payload)) {
				break index;
			}
		};

		assert!(boundary > 0, "the break cannot be in the connection's first payload");
		assert!(
			received[boundary].0 > received[0].0.saturating_add(Duration::from_millis(100)),
			"the new generation must be stamped at the wall clock it was muxed at, \
			 not back at the first packet ({:?} after it)",
			received[boundary].0.saturating_duration_since(received[0].0),
		);
		assert!(
			received[boundary].0 > received[boundary - 1].0,
			"the new generation starts its own payload rather than joining the old tail's",
		);

		drop(receiver);
		egress.abort();
	}

	/// One publisher identity of `live`: an announced broadcast under its own identity with one
	/// Legacy AAC track, for the egress tests.
	struct Identity {
		_route: moq_net::origin::Route,
		catalog: moq_mux::catalog::Producer<moq_mux::container::ts::Ext>,
		audio: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
	}

	impl Identity {
		fn publish(origin: &moq_net::origin::Producer, track: &str) -> Self {
			let route = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
			let mut catalog = moq_mux::catalog::Producer::new(
				&mut route.broadcast().clone(),
				moq_mux::catalog::Config::default()
					.with_catalog(moq_mux::catalog::hang::Catalog::<moq_mux::container::ts::Ext>::default()),
			)
			.unwrap();
			let audio = route
				.broadcast()
				.create_track(track, hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
			config.description = Some(Bytes::from_static(&[0x11, 0x90]));
			config.container = hang::catalog::Container::Legacy;
			catalog
				.modify(None)
				.unwrap()
				.audio
				.renditions
				.insert(track.to_string(), config);
			let audio = moq_mux::container::Producer::new(
				audio,
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
			);
			Self {
				_route: route,
				catalog,
				audio,
			}
		}

		/// Write `count` 100ms frames from `offset` microseconds, in one-second groups.
		fn write(&mut self, count: u64, offset: u64) {
			for i in 0..count {
				self.audio
					.write(
						Frame::new(
							moq_net::Timestamp::from_micros(offset + i * 100_000).unwrap(),
							bytes::Bytes::from_iter((0..180u16).map(|b| (b ^ i as u16) as u8)),
						)
						.with_keyframe(i % 10 == 0),
					)
					.unwrap();
				if i % 10 == 9 {
					self.audio.cut(None).unwrap();
				}
			}
		}

		/// End the broadcast cleanly.
		fn finish(mut self) {
			let _finished = self.audio.finish().unwrap();
			self.catalog.finish().unwrap();
		}
	}

	/// Accept one `m=request` caller for `live` with `follow` and `stitch`, returning the
	/// receiving socket and the egress task.
	async fn egress(
		origin: &moq_net::origin::Producer,
		follow: Duration,
		stitch: bool,
	) -> (Connection, tokio::task::JoinHandle<Result<()>>) {
		kio::clock::host_time(); // real SRT sockets
		const LATENCY: Duration = Duration::from_millis(300);
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
			.await
			.unwrap();
		let addr = server.local_addr();
		let caller = tokio::spawn(call(addr, "#!::r=live,m=request", LATENCY));
		let Request::Play(play) = server.accept().await.expect("an SRT request") else {
			panic!("m=request must create a play request");
		};
		let consumer = origin.consume();
		let task = tokio::spawn(async move {
			let _server = server;
			play.accept(Export {
				subscriber: &consumer,
				broadcast: moq_net::Path::from_static("live"),
				follow,
				stitch,
				wire: Wire::new(),
				passphrase: None,
			})
			.await
		});
		(caller.await.unwrap(), task)
	}

	/// The `version_number` of each PAT section a payload starts.
	fn pat_versions(payload: &[u8]) -> Vec<u8> {
		payload
			.as_chunks::<188>()
			.0
			.iter()
			.filter(|p| (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == 0 && p[1] & 0x40 != 0)
			.map(|p| {
				let start = 4 + if p[3] & 0x20 != 0 { 1 + usize::from(p[4]) } else { 0 };
				let section = start + 1 + usize::from(p[start]);
				(p[section + 5] >> 1) & 0x1f
			})
			.collect()
	}

	/// With stitch, another identity replacing the broadcast switches the program on the same
	/// SRT connection: the caller keeps receiving, now under a new PAT version.
	#[tokio::test]
	async fn a_stitched_replacement_keeps_the_srt_connection() {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let mut old = Identity::publish(&origin, "old.aac");
		let (mut receiver, egress) = egress(&origin, Duration::from_secs(10), true).await;

		old.write(30, 600_000_000);
		let first = kio::clock::timeout(Duration::from_secs(10), receiver.recv())
			.await
			.expect("the first payload never arrived")
			.expect("the SRT egress closed early");
		assert_eq!(pat_versions(&first.1), [0], "the old program opens the connection");

		// The replacement starts its own timeline over while the old identity stays up.
		let mut new = Identity::publish(&origin, "new.aac");
		new.write(30, 0);
		kio::clock::timeout(Duration::from_secs(10), async {
			loop {
				let (_, payload) = receiver.recv().await.expect("the SRT egress closed at the switch");
				if pat_versions(&payload).contains(&1) {
					break;
				}
			}
		})
		.await
		.expect("the switched program never arrived");

		drop((old, new, receiver));
		egress.abort();
	}

	/// An end that nothing replaces closes the SRT stream once the follow runs out, so a
	/// finished broadcast never leaves a caller connected indefinitely.
	#[tokio::test]
	async fn an_unreplaced_end_closes_the_srt_stream_once_the_follow_ends() {
		const FOLLOW: Duration = Duration::from_secs(1);
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let mut live = Identity::publish(&origin, "a.aac");
		let (mut receiver, egress) = egress(&origin, FOLLOW, false).await;

		live.write(5, 0);
		kio::clock::timeout(Duration::from_secs(10), receiver.recv())
			.await
			.expect("the first payload never arrived")
			.expect("the SRT egress closed early");
		let ended = kio::clock::now();
		live.finish();

		kio::clock::timeout(Duration::from_secs(10), async {
			while receiver.recv().await.is_some() {}
		})
		.await
		.expect("the SRT stream stayed open past the follow");
		assert!(ended.elapsed() >= FOLLOW, "closed after only {:?}", ended.elapsed());
		egress.await.unwrap().unwrap();
	}

	/// A caller hanging up while the egress follows ends it then, rather than holding the
	/// task and its socket until the follow runs out.
	#[tokio::test]
	async fn a_caller_hanging_up_during_the_follow_ends_the_egress() {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let mut live = Identity::publish(&origin, "a.aac");
		let (mut receiver, egress) = egress(&origin, Duration::from_secs(600), false).await;

		live.write(5, 0);
		kio::clock::timeout(Duration::from_secs(10), receiver.recv())
			.await
			.expect("the first payload never arrived")
			.expect("the SRT egress closed early");
		live.finish();
		// Take everything the broadcast sent, so the egress is following when the caller goes.
		while let Ok(Some(_)) = kio::clock::timeout(Duration::from_secs(2), receiver.recv()).await {}
		drop(receiver);

		kio::clock::timeout(Duration::from_secs(10), egress)
			.await
			.expect("the egress outlived its caller")
			.unwrap()
			.unwrap();
	}

	/// Whether a payload carries a TS packet whose adaptation field sets
	/// `discontinuity_indicator`: the muxer flags the new generation's leading clock
	/// packet with it and nothing else.
	fn flags_a_break(payload: &[u8]) -> bool {
		payload
			.as_chunks::<188>()
			.0
			.iter()
			.any(|packet| packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0)
	}

	fn parse(s: &str) -> Option<(String, ConnectionMode)> {
		parse_stream_id(Some(s))
	}

	#[test]
	fn standard_resource_form() {
		let (resource, mode) = parse("#!::r=live/cam0,m=publish").unwrap();
		assert_eq!(resource, "live/cam0");
		assert_eq!(mode, ConnectionMode::Publish);
	}

	#[test]
	fn request_mode_is_egress() {
		let (resource, mode) = parse("#!::r=live/cam0,m=request").unwrap();
		assert_eq!(resource, "live/cam0");
		assert_eq!(mode, ConnectionMode::Request);
	}

	#[test]
	fn absent_mode_defaults_to_publish() {
		// Both a bare stream id and an `r=`-only ACL ingest by default.
		assert_eq!(parse("app/key").unwrap().1, ConnectionMode::Publish);
		assert_eq!(parse("#!::r=cam0").unwrap().1, ConnectionMode::Publish);
	}

	#[test]
	fn raw_stream_id() {
		let (resource, mode) = parse("app/key").unwrap();
		assert_eq!(resource, "app/key");
		assert_eq!(mode, ConnectionMode::Publish);
	}

	#[test]
	fn missing_or_empty_is_rejected() {
		assert!(parse_stream_id(None).is_none());
		assert!(parse("").is_none());
		assert!(parse("#!::").is_none());
	}

	const PASSPHRASE: &str = "correct horse battery";

	/// TSBPD holds every payload for the negotiated latency, so a short one keeps these quick.
	const LATENCY: Duration = Duration::from_millis(50);

	async fn loopback() -> Server {
		kio::clock::host_time(); // real SRT sockets
		Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
			.await
			.unwrap()
	}

	/// A caller's options, encrypting with `passphrase` and advertising `key_size`.
	fn encrypted(passphrase: &str, key_size: KeySize) -> SocketOptions {
		let mut caller = options(LATENCY);
		caller.encryption.key_size = key_size;
		caller.encryption.passphrase = Some(passphrase.to_string().try_into().unwrap());
		caller
	}

	/// Dial `server` with `caller` while it accepts the play with `passphrase`, handing back both
	/// handshakes.
	async fn handshake(
		server: &mut Server,
		passphrase: Option<&str>,
		caller: SocketOptions,
	) -> (Result<Connection>, std::io::Result<Connection>) {
		let addr = server.local_addr();
		let passphrase = passphrase.map(|text| text.parse::<Passphrase>().unwrap());
		let handshakes = async {
			tokio::join!(
				async {
					let Some(Request::Play(play)) = server.accept().await else {
						panic!("m=request must create a play request");
					};
					play.0.accept(passphrase.as_ref(), MediaDirection::Send).await
				},
				crate::srt::call(addr, "#!::r=encrypted,m=request".parse().unwrap(), caller),
			)
		};
		kio::clock::timeout(Duration::from_secs(10), handshakes)
			.await
			.expect("the SRT handshake hung")
	}

	/// The reason a refused caller saw.
	fn refusal(caller: std::io::Result<Connection>) -> RejectReason {
		let err = match caller {
			Ok(_) => panic!("a refused SRT caller connected"),
			Err(err) => err,
		};
		assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused, "{err}");
		match err.get_ref().and_then(|err| err.downcast_ref::<ConnectionReject>()) {
			Some(ConnectionReject::Rejected(reason)) => *reason,
			other => panic!("not a rejection: {other:?}"),
		}
	}

	/// The reason the listener gave for refusing a caller it was told to accept.
	fn refused(accepted: Result<Connection>) -> RejectReason {
		let err = match accepted {
			Ok(_) => panic!("a refused SRT caller was accepted"),
			Err(Error::Io(err)) => err,
			Err(err) => panic!("not an I/O error: {err}"),
		};
		assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused, "{err}");
		match err.get_ref().and_then(|err| err.downcast_ref::<ConnectionReject>()) {
			Some(ConnectionReject::Rejecting(reason)) => *reason,
			other => panic!("not a refusal: {other:?}"),
		}
	}

	/// A caller with the passphrase connects, and what it receives was decrypted with it,
	/// whether it advertises its key size or leaves it to the listener as libsrt does by default.
	#[tokio::test]
	async fn a_passphrase_encrypts_the_connection() {
		let mut server = loopback().await;
		for key_size in [KeySize::Unspecified, KeySize::AES128, KeySize::AES256] {
			let (sender, receiver) = handshake(&mut server, Some(PASSPHRASE), encrypted(PASSPHRASE, key_size)).await;
			let (mut sender, mut receiver) = (sender.unwrap(), receiver.unwrap());
			sender
				.send(kio::clock::now(), Bytes::from_static(b"plaintext"))
				.await
				.unwrap();
			let (_, payload) = kio::clock::timeout(Duration::from_secs(3), receiver.recv())
				.await
				.expect("the encrypted payload never arrived")
				.expect("the connection closed");
			assert_eq!(payload.as_ref(), b"plaintext", "key size {key_size:?}");
		}
	}

	#[tokio::test]
	async fn a_caller_without_the_passphrase_is_refused() {
		let mut server = loopback().await;
		let (accepted, caller) = handshake(&mut server, Some(PASSPHRASE), options(LATENCY)).await;
		assert_eq!(refused(accepted), RejectReason::Core(CoreRejectReason::Unsecure));
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::Unsecure));
	}

	#[tokio::test]
	async fn a_wrong_passphrase_is_refused() {
		let mut server = loopback().await;
		let caller = encrypted("the wrong passphrase", KeySize::Unspecified);
		let (accepted, caller) = handshake(&mut server, Some(PASSPHRASE), caller).await;
		assert_eq!(refused(accepted), RejectReason::Core(CoreRejectReason::BadSecret));
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::BadSecret));
	}

	/// A caller that sends keys to a listener accepting it without a passphrase is refused, as
	/// libsrt refuses it, and the listener keeps serving the next caller. srt-protocol panicked
	/// here, taking every connection on the listener down, including for a caller advertising
	/// no key size (libsrt without `pbkeylen`).
	#[tokio::test]
	async fn an_encrypted_caller_is_refused_and_the_listener_keeps_serving() {
		let mut server = loopback().await;
		for key_size in [KeySize::Unspecified, KeySize::AES128] {
			let (accepted, caller) = handshake(&mut server, None, encrypted(PASSPHRASE, key_size)).await;
			assert!(matches!(accepted, Err(Error::Encrypted)), "key size {key_size:?}");
			assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::Unsecure));
		}

		let (accepted, caller) = handshake(&mut server, None, options(LATENCY)).await;
		accepted.expect("the listener stopped serving");
		caller.expect("a plaintext caller connects");
	}

	/// A caller asking for a feature the listener lacks, in a handshake extension srt-protocol
	/// panicked parsing, is refused with libsrt's reason before access control, and the listener
	/// keeps serving the next caller.
	#[tokio::test]
	async fn an_unsupported_extension_is_refused_and_the_listener_keeps_serving() {
		use kodecs_srt::caller::{ConclusionStep, Connect, InductionStep};
		use kodecs_srt::packet::Packet;
		use kodecs_srt::settings::ConnInitSettings;

		/// Send `datagram` to `to` and parse the listener's answer.
		async fn exchange(socket: &tokio::net::UdpSocket, to: SocketAddr, datagram: &[u8]) -> Packet {
			socket.send_to(datagram, to).await.unwrap();
			let mut buffer = vec![0; 1500];
			let (size, _) = kio::clock::timeout(Duration::from_secs(3), socket.recv_from(&mut buffer))
				.await
				.expect("the listener never answered")
				.unwrap();
			Packet::parse(&mut &buffer[..size], false).unwrap()
		}

		let mut server = loopback().await;
		let addr = server.local_addr();
		let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let now = kodecs_srt::Instant::ZERO;
		// Each extension block as libsrt sends it: the `file` congestion controller (type 6, one
		// little-endian word), a packet filter (7), and a group (8).
		let cases: [(u16, &[u8; 4], CoreRejectReason); 3] = [
			(6, b"elif", CoreRejectReason::Congestion),
			(7, b"cef\0", CoreRejectReason::Filter),
			(8, &[0; 4], CoreRejectReason::Group),
		];
		for (extension, body, expected) in cases {
			let settings = ConnInitSettings::try_from(options(LATENCY)).unwrap();
			let stream_id = "#!::r=feature,m=publish".parse().unwrap();
			let connect = Connect::new(addr, socket.local_addr().unwrap().ip(), settings, Some(stream_id));
			let (connect, (induction, _)) = connect.start();
			let mut datagram = Vec::new();
			induction.serialize(&mut datagram);
			let answer = exchange(&socket, addr, &datagram).await;
			let InductionStep::Concluding(connect, (conclusion, _)) = connect.handle_packet(Ok((answer, addr)), now)
			else {
				panic!("the caller sent no conclusion");
			};
			datagram.clear();
			conclusion.serialize(&mut datagram);
			datagram.extend_from_slice(&extension.to_be_bytes());
			datagram.extend_from_slice(&1u16.to_be_bytes()); // one word
			datagram.extend_from_slice(body);
			let answer = exchange(&socket, addr, &datagram).await;
			match connect.handle_packet(Ok((answer, addr)), now) {
				ConclusionStep::Rejected(ConnectionReject::Rejected(reason)) => {
					assert_eq!(reason, RejectReason::Core(expected), "extension {extension}")
				}
				other => panic!("extension {extension} was not refused: {other:?}"),
			}
		}

		let (accepted, caller) = handshake(&mut server, None, options(LATENCY)).await;
		accepted.expect("the listener stopped serving");
		caller.expect("a plain caller connects");
	}
}
