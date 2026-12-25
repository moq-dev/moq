//! RTMP client (dial-out): connect to a remote RTMP server and bridge it to MoQ.
//!
//! The mirror of [`crate::server`]: where that runs a listener and accepts
//! publishers/players, this *dials* a remote `rtmp://host[:1935]/<app>/<key>` and
//! drives a [`kodecs_rtmp::Client`] in one of two directions:
//!
//! - **[`Client::publish`] (push / restream)**: read a MoQ broadcast from an
//!   origin, mux it to FLV with [`moq_mux`], split it back into tags, and publish
//!   each as an RTMP audio/video message. This restreams MoQ out to a remote
//!   ingest (e.g. `rtmp://a.rtmp.youtube.com/live2/<key>`, Twitch, an SRS/nginx
//!   relay). The egress counterpart of the listener's play path.
//! - **[`Client::pull`] (ingest)**: play a stream from the remote, receive its FLV
//!   tags, demux them with [`moq_mux`], and publish the result into an origin as an
//!   ordinary MoQ broadcast. This ingests a remote RTMP source (e.g. pull from
//!   another relay). The ingest counterpart of the listener's publish path.
//!
//! Both legacy RTMP (H.264 + AAC, MP3) and enhanced RTMP (E-RTMP) work in each
//! direction: the codec handling lives in the [`moq_mux`] FLV demuxer/muxer, and
//! this module only drives the RTMP client transport. It reuses the same
//! [`crate::flv`] tag framing and moq-mux import/export plumbing as the server.
//!
//! Transport: [`Client::connect`] dials an `rtmp://` or `rtmps://` URL itself.
//! For any other transport, establish the stream yourself and hand it to
//! [`Client::with_stream`] with the URL it reaches; everything here is generic
//! over the [`crate::Stream`] trait.

use std::time::Duration;

use bytes::Bytes;
use kodecs_rtmp::client as rtmp;
use kodecs_rtmp::server;
use kodecs_rtmp::time::RtmpTimestamp;
use moq_mux::catalog::{CatalogFormat, Stream as CatalogStream};
use moq_mux::container::flv::{Export as FlvExport, Import as FlvImport};
use moq_net::origin;
use rand::RngExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::Result;
use crate::flv;
use crate::server::{Capabilities, Conn, Stream, play_selection};
use crate::wire::Wire;
use url::Url;

/// An established transport to a remote RTMP server, to publish a MoQ broadcast to it or pull
/// a stream from it into an origin.
///
/// Build it with [`connect`](Self::connect) (dial `rtmp://` or `rtmps://`) or
/// [`with_stream`](Self::with_stream) (bring your own transport).
/// Then pick a direction, which speaks RTMP from the handshake on, since the remote
/// serves one publish or play per connection:
///
/// - [`publish`](Self::publish): MoQ broadcast -> remote (push / restream).
/// - [`forward`](Self::forward): RTMP messages -> remote, as received.
/// - [`pull`](Self::pull): remote stream -> MoQ origin (ingest).
///
/// Pick it promptly: nothing is known of the remote until then, and servers drop a connection
/// whose handshake never starts. To have a destination ready ahead of its source, call
/// [`forward`](Self::forward) early and hold the [`Forward`] it returns, reading and flushing it
/// so the remote's pings are answered.
///
/// `S` is the underlying stream: a [`Conn`] from [`connect`](Self::connect), or
/// your own transport via [`with_stream`](Self::with_stream).
pub struct Client<S = Conn> {
	stream: S,
	/// The `<app>` to connect to, logged in place of the stream key.
	app: String,
	tc_url: String,
}

/// Where [`Client::connect`] dials, and the TLS it uses for `rtmps://`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Connect {
	/// `rtmp://host[:1935]/<app>` or `rtmps://host[:443]/<app>`, without the stream key.
	pub url: Url,

	/// Which resolved destinations to dial. Defaults to every address.
	pub policy: kuic_sock::DialPolicy,

	/// The TLS client configuration for `rtmps://`, which requires one.
	pub tls: Option<std::sync::Arc<rustls::ClientConfig>>,
}

impl Connect {
	/// Dial `url` (`rtmp://host[:port]/<app>` or `rtmps://...`), without TLS until
	/// [`with_tls`](Self::with_tls) supplies it.
	pub fn new(url: Url) -> Self {
		Self {
			url,
			policy: Default::default(),
			tls: None,
		}
	}

	/// Use `tls` to dial `rtmps://`; it decides which server certificates to trust.
	pub fn with_tls(mut self, tls: impl Into<Option<std::sync::Arc<rustls::ClientConfig>>>) -> Self {
		self.tls = tls.into();
		self
	}
}

/// What [`Client::publish`] pushes to the remote, and under which stream key.
#[non_exhaustive]
pub struct Push<'a> {
	/// The stream key to publish on, the final component of `rtmp://host/<app>/<key>`.
	pub stream_key: &'a str,
	/// The resolved broadcast to restream; the FLV export resolves any sibling broadcast a
	/// rendition's catalog `broadcast` field references through its origin.
	pub source: moq_mux::Source,
	/// The FLV release delay and stalled-group budget. Defaults to 500 ms; zero releases
	/// available frames immediately without deadline drops.
	pub delay: Duration,
}

impl<'a> Push<'a> {
	/// Push `source` on `stream_key` with the default delay.
	pub fn new(stream_key: &'a str, source: moq_mux::Source) -> Self {
		Self {
			stream_key,
			source,
			delay: crate::DEFAULT_DELAY,
		}
	}
}

/// What [`Client::pull`] plays from the remote, and where and how it publishes it.
#[non_exhaustive]
pub struct Pull<'a> {
	/// The stream key to play, the final component of `rtmp://host/<app>/<key>`.
	pub stream_key: &'a str,
	/// The producer the media is published into.
	pub publisher: &'a origin::Producer,
	/// The broadcast to publish, relative to the producer's root.
	pub broadcast: moq_net::Path,
	/// How the ingested broadcast is published.
	pub ingest: moq_mux::Ingest,
}

impl<'a> Pull<'a> {
	/// Play `stream_key` into `publisher` under `broadcast` with the default
	/// [`Ingest`](moq_mux::Ingest).
	pub fn new(stream_key: &'a str, publisher: &'a origin::Producer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			stream_key,
			publisher,
			broadcast: broadcast.into(),
			ingest: moq_mux::Ingest::default(),
		}
	}
}

/// What an RTMP URL names: whether it is RTMPS, the host and port to dial, the app,
/// and the `tcUrl` to advertise.
struct Target {
	secure: bool,
	host: url::Host<String>,
	port: u16,
	app: String,
	tc_url: String,
}

impl Target {
	/// Parse `rtmp[s]://host[:port]/<app>`. The path holds the app alone, so a stream
	/// key passed by mistake is refused instead of leaking into the `tcUrl`.
	fn parse(url: &Url) -> Result<Self> {
		let secure = match url.scheme() {
			"rtmp" => false,
			"rtmps" => true,
			other => {
				return Err(crate::Error::Session(format!(
					"rtmp url must use rtmp:// or rtmps://, not {other}://"
				)));
			}
		};
		let host = url
			.host()
			.ok_or_else(|| crate::Error::Session("rtmp url is missing a host".into()))?
			.to_owned();
		if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
			return Err(crate::Error::Session(
				"rtmp url must be scheme://host[:port]/<app>, with no credentials, query, or fragment".into(),
			));
		}
		let app = url.path().trim_matches('/');
		if app.is_empty() || app.contains('/') {
			return Err(crate::Error::Session(
				"rtmp url path must be the app alone, without the stream key: scheme://host[:port]/<app>".into(),
			));
		}
		let port = url.port().unwrap_or(if secure { 443 } else { 1935 });
		let tc_url = match url.port() {
			Some(port) => format!("{}://{host}:{port}/{app}", url.scheme()),
			None => format!("{}://{host}/{app}", url.scheme()),
		};
		Ok(Self {
			secure,
			host,
			port,
			app: app.to_string(),
			tc_url,
		})
	}
}

impl Client<Conn> {
	/// Dial `connect.url`, completing the TLS handshake against its host for `rtmps://`.
	///
	/// The RTMP handshake and `connect` follow once a direction is picked, for the URL's app
	/// and with a `tcUrl` of its scheme, host, port if it names one, and app. A remote that
	/// does not speak RTMP or refuses the app fails that call.
	pub async fn connect(connect: Connect) -> Result<Self> {
		let target = Target::parse(&connect.url)?;
		let tls = match (target.secure, connect.tls) {
			(true, None) => {
				return Err(crate::Error::Session(
					"rtmps:// needs a TLS client configuration".into(),
				));
			}
			(true, Some(tls)) => Some(tokio_rustls::TlsConnector::from(tls)),
			(false, _) => None,
		};

		kio::clock::timeout(crate::server::REQUEST_TIMEOUT, async {
			// RTMP URLs can also represent numeric addresses as domains. Resolve once and
			// pass only checked addresses to TCP, retaining the original host for TLS.
			let mut addresses: Vec<std::net::SocketAddr> = match &target.host {
				url::Host::Domain(name) => tokio::net::lookup_host((name.as_str(), target.port)).await?.collect(),
				url::Host::Ipv4(ip) => vec![(*ip, target.port).into()],
				url::Host::Ipv6(ip) => vec![(*ip, target.port).into()],
			};
			let nonempty = !addresses.is_empty();
			addresses.retain(|addr| connect.policy.allows(addr.ip()));
			if nonempty && addresses.is_empty() {
				return Err(crate::Error::DialRefused);
			}
			let stream = TcpStream::connect(addresses.as_slice()).await?;
			crate::server::configure_socket(&stream, stream.peer_addr()?);
			let conn = match tls {
				Some(connector) => {
					let name = match &target.host {
						url::Host::Domain(name) => rustls::pki_types::ServerName::try_from(name.clone())
							.map_err(|e| crate::Error::Session(format!("rtmps host is not a valid TLS name: {e}")))?,
						url::Host::Ipv4(ip) => rustls::pki_types::ServerName::from(std::net::IpAddr::from(*ip)),
						url::Host::Ipv6(ip) => rustls::pki_types::ServerName::from(std::net::IpAddr::from(*ip)),
					};
					let tls = connector
						.connect(name, stream)
						.await
						.map_err(|e| crate::Error::Session(format!("rtmps tls handshake: {e}")))?;
					Conn(crate::server::Transport::Tls(Box::new(tls.into())))
				}
				None => Conn(crate::server::Transport::Plain(stream)),
			};
			Ok(Self {
				stream: conn,
				app: target.app,
				tc_url: target.tc_url,
			})
		})
		.await
		.map_err(|_| crate::Error::Session("RTMP connection timed out".into()))?
	}
}

impl<S: Stream> Client<S> {
	/// Dial over an already-established byte stream that reaches `url`
	/// (`rtmp[s]://host[:port]/<app>`), which names the app and the `tcUrl` to advertise.
	///
	/// The bring-your-own-transport entry point: establish the connection (and any
	/// TLS) yourself, then hand the stream here. As with [`connect`](Client::connect), the
	/// RTMP handshake waits for a direction.
	pub async fn with_stream(stream: S, url: &Url) -> Result<Self> {
		let target = Target::parse(url)?;
		Ok(Self {
			stream,
			app: target.app,
			tc_url: target.tc_url,
		})
	}

	/// Run the RTMP handshake, `connect`, and the request `ask` makes for `stream_key`, until the
	/// remote accepts it.
	async fn request<R: rtmp::Role>(
		self,
		direction: Direction,
		ask: fn(rtmp::Config, &str, &str, [u8; 32]) -> kodecs_rtmp::Client<R>,
		stream_key: &str,
	) -> Result<(Wire<S>, R)> {
		let mut config = rtmp::Config::default();
		config.tc_url = Some(self.tc_url);
		let mut wire = Wire::new(self.stream);
		let mut client = ask(config, &self.app, stream_key, kio::clock::rng().random());
		kio::clock::timeout(crate::server::REQUEST_TIMEOUT, async {
			loop {
				client = match client.poll_ready(wire.elapsed()) {
					rtmp::Step::Pending(client) => client,
					rtmp::Step::Ready(role) => return Ok((wire, role)),
					rtmp::Step::Refused { refusal, .. } => {
						return Err(crate::Error::Session(format!(
							"rtmp {} rejected by remote: {}: {}",
							refusal.command, refusal.code, refusal.description
						)));
					}
					rtmp::Step::Failed { error, .. } => return Err(crate::wire::rtmp(error)),
				};
				if !wire.exchange(client.io()).await? {
					return Err(crate::Error::Session(format!(
						"rtmp server closed before {direction} was accepted"
					)));
				}
			}
		})
		.await
		.map_err(|_| crate::Error::Session(format!("RTMP {direction} request timed out")))?
	}

	/// Push a MoQ broadcast out to the remote: request `publish` on the [`Push`]'s stream
	/// key, mux its source to FLV, and send each tag as an RTMP audio/video message
	/// until the broadcast ends or the connection drops.
	/// Selects the best rendition per kind the server accepts, returning
	/// [`crate::Error::Unsupported`] if an enabled kind has no compatible rendition.
	///
	/// This future resolves when the broadcast ends, so callers usually run it on its own
	/// task.
	pub async fn publish(self, push: Push<'_>) -> Result<()> {
		let Push {
			stream_key,
			source,
			delay,
		} = push;
		let path = source.broadcast().info().path.clone();
		let app = self.app.clone();
		let (mut wire, mut remote) = self
			.request(Direction::Publish, kodecs_rtmp::Client::publish, stream_key)
			.await?;
		let capabilities = {
			let connected = remote.connected();
			Capabilities::ingest(connected.video_fourccs.clone(), connected.audio_fourccs.clone())
		};

		// The stream key is the ingest credential (`rtmp://host/<app>/<key>`), so the
		// app and broadcast path stand in for it.
		tracing::info!(%app, %path, "rtmp publish accepted by remote");

		// Answer what arrived alongside the acceptance before streaming.
		answer(&mut wire, &mut remote).await?;

		let select = {
			let mut check = source.catalog::<()>(CatalogFormat::default()).await?;
			// Keep answering control traffic while a live source waits for its first media.
			loop {
				tokio::select! {
					snapshot = check.next() => {
						let Some(snapshot) = snapshot? else {
							return finish_publish(wire, remote).await;
						};
						let catalog = snapshot.value;
						if catalog.video.enabled().next().is_some() || catalog.audio.enabled().next().is_some() {
							break play_selection(&catalog, &capabilities).map_err(crate::Error::Unsupported)?;
						}
					}
					connected = wire.read(remote.io()) => {
						if !connected? {
							return Ok(());
						}
						answer(&mut wire, &mut remote).await?;
					}
				}
			}
		};
		// As in Play::accept, restart from the current snapshot and filter all later updates.
		let catalog = source.catalog::<()>(CatalogFormat::default()).await?.select(select);
		let mut export = FlvExport::new(source, catalog).with_delay(crate::released(delay));
		let mut tags = flv::TagReader::new();

		loop {
			tokio::select! {
				// Media from the broadcast: split into tags and publish each one.
				chunk = export.next() => match chunk? {
					Some(bytes) => {
						tags.push(&bytes);
						while let Some(tag) = tags.next().map_err(crate::Error::session)? {
							let ts = RtmpTimestamp::new(tag.timestamp);
							match tag.tag_type {
								flv::TAG_VIDEO => remote.send_video(tag.body, ts),
								flv::TAG_AUDIO => remote.send_audio(tag.body, ts),
								_ => continue,
							}
							.map_err(crate::wire::rtmp)?;
						}
						wire.flush(remote.io()).await?;
					}
					None => return finish_publish(wire, remote).await,
				},
				// Server input (acks, pings): answer it so the connection stays healthy.
				connected = wire.read(remote.io()) => {
					if !connected? {
						break;
					}
					answer(&mut wire, &mut remote).await?;
				}
			}
		}

		wire.stream.shutdown().await.ok();
		Ok(())
	}

	/// Publish on `stream_key` at the remote for a [`Publish`](crate::Publish) to relay its
	/// messages to, returning once the remote accepts.
	///
	/// Pass the call, still pending, to [`Publish::forward`](crate::Publish::forward). An error is the
	/// remote refusing the publish, closing, or not answering within the request budget.
	pub async fn forward(self, stream_key: &str) -> Result<Forward<S>> {
		let deadline = kio::clock::Instant::now().saturating_add(crate::server::REQUEST_TIMEOUT);
		let app = self.app.clone();
		let (wire, remote) = self
			.request(Direction::Publish, kodecs_rtmp::Client::publish, stream_key)
			.await?;
		// The stream key is the remote's ingest credential, so only the app is logged.
		tracing::debug!(%app, "rtmp forward accepted by remote");

		let mut forward = Forward {
			wire,
			remote,
			failed: false,
		};
		// Answer what arrived alongside the acceptance, such as a ping, and fail on a
		// status that already ended the publish, within the same request budget.
		kio::clock::timeout_at(deadline, forward.flush())
			.await
			.map_err(|_| crate::Error::Session("RTMP forward request timed out".into()))??;
		Ok(forward)
	}

	/// Pull a remote stream into an origin: request `play` on the [`Pull`]'s stream key,
	/// receive its FLV tags, demux them, and publish the result as its broadcast, as its
	/// ingest says, until the remote stops or the connection drops.
	///
	/// This future resolves when the remote stream ends, so callers usually run it
	/// on its own task.
	///
	/// A remote that completes the play (`NetStream.Play.Complete` or `NetStream.Play.Stop`, at a
	/// non-error level) ends cleanly: the finished broadcast stays up for the ingest's
	/// [linger](moq_mux::Ingest::linger), and the future resolves after that. Dropping the
	/// future ends the linger early. A connection that drops first, or the ingest's
	/// [stop](moq_mux::Ingest::stop), finishes the broadcast and closes it at once.
	pub async fn pull(self, pull: Pull<'_>) -> Result<()> {
		let Pull {
			stream_key,
			publisher: origin,
			broadcast: path,
			ingest,
		} = pull;
		let app = self.app.clone();
		let (wire, remote) = tokio::select! {
			biased;
			() = ingest.stop.stopped() => return Ok(()),
			result = self.request(Direction::Play, kodecs_rtmp::Client::play, stream_key) => result?,
		};

		// A budget of its own, so this publisher's newest groups never crowd out another's.
		let limited = (ingest.live_edges).map(|limit| origin.clone().with_live_edges(Some(limit)));
		let origin = limited.as_ref().unwrap_or(origin);
		let mut publisher = Publisher::new(origin, path.as_str(), ingest.catalog())?;

		// The stream key is the ingest credential (`rtmp://host/<app>/<key>`), so the
		// app and broadcast path stand in for it.
		tracing::info!(%app, %path, identity = %publisher.route.identity(), "rtmp play accepted by remote");

		// Hangs up as it returns, since the remote is done.
		let result = pull_media(wire, remote, &mut publisher, &ingest.stop).await;
		match result {
			// A clean end: serve the finished broadcast for the linger, so a subscriber that
			// arrives after the end still gets the tail.
			Ok(true) => {
				let linger = ingest.linger;
				match publisher.finish(linger) {
					Ok(publisher) => {
						tracing::info!(%path, ?linger, "rtmp play completed, serving the finished broadcast");
						tokio::select! {
							() = publisher.wait() => {}
							() = ingest.stop.stopped() => {}
						}
					}
					Err(err) => tracing::debug!(%err, "error finishing RTMP pull"),
				}
			}
			// The connection dropped without completing the play, or the ingest stopped: flush,
			// then close at once.
			Ok(false) => {
				if let Err(err) = publisher.close() {
					tracing::debug!(%err, "error closing RTMP pull");
				}
			}
			// The read loop failed (a protocol error): returning drops the publisher's tracks
			// unfinished.
			Err(err) => return Err(err),
		}
		Ok(())
	}
}

/// Answer what the remote of a publish sent, failing once it ends the publish.
async fn answer<S: Stream>(wire: &mut Wire<S>, remote: &mut rtmp::Publisher) -> Result<()> {
	// Its statuses short of a failure mean nothing to a publish.
	while remote.poll_status(wire.elapsed()).map_err(crate::wire::rtmp)?.is_some() {}
	Ok(wire.flush(remote.io()).await?)
}

/// Unpublish, even when the broadcast ended before its first media, and shut down the transport.
async fn finish_publish<S: Stream>(mut wire: Wire<S>, remote: rtmp::Publisher) -> Result<()> {
	let mut io = remote.finish(wire.elapsed()).map_err(crate::wire::rtmp)?;
	wire.flush(&mut io).await?;
	wire.stream.shutdown().await.ok();
	Ok(())
}

/// Read messages from the remote and feed them to `publisher` until the remote
/// completes the play (`true`), or the connection closes or `stop` fires (`false`).
///
/// Split out from [`Client::pull`] so a read/demux error propagates to the caller, which
/// drops the publisher unfinished rather than finishing it.
async fn pull_media<S: Stream>(
	mut wire: Wire<S>,
	mut remote: rtmp::Player,
	publisher: &mut Publisher,
	stop: &moq_mux::Stop,
) -> Result<bool> {
	loop {
		loop {
			let message = remote.poll_message(wire.elapsed()).map_err(crate::wire::rtmp)?;
			tokio::select! {
				biased;
				() = std::future::ready(()), if !wire.owes(remote.io()) => {}
				() = stop.stopped() => return Ok(false),
				result = kio::clock::timeout_at(publisher.media_deadline, wire.flush(remote.io())) => {
					result
						.map_err(|_| crate::Error::Session("remote blocked RTMP control output before the media deadline".into()))??;
				}
			}
			match message {
				// A timestamp restart ends this publisher; isolated malformed tags are skipped.
				Some(rtmp::Message::Video { data, timestamp }) => publisher
					.push(flv::TAG_VIDEO, timestamp.value, &data)
					.map_err(crate::Error::session)?,
				Some(rtmp::Message::Audio { data, timestamp }) => publisher
					.push(flv::TAG_AUDIO, timestamp.value, &data)
					.map_err(crate::Error::session)?,
				// Codec config arrives in the sequence-header tags, so only the rates are read.
				Some(rtmp::Message::Data { data, timestamp }) => {
					if !publisher
						.describe(timestamp.value, &data)
						.map_err(crate::Error::session)?
					{
						publisher.metadata.record();
					}
				}
				// The remote's clean end of the stream it plays out, after its final media.
				Some(rtmp::Message::End) => {
					tracing::debug!("rtmp play completed by remote");
					return Ok(true);
				}
				Some(rtmp::Message::Status(status)) if status.code == "NetStream.Play.Stop" => {
					tracing::debug!("rtmp play stopped by remote");
					return Ok(true);
				}
				Some(_) => {}
				None => break,
			}
		}
		let connected = tokio::select! {
			() = stop.stopped() => return Ok(false),
			connected = wire.read(remote.io()) => connected?,
			_ = kio::clock::sleep_until(publisher.media_deadline) => {
				return Err(crate::Error::Session("remote sent no RTMP media before timeout".into()));
			}
		};
		if !connected {
			return Ok(false);
		}
	}
}

/// A publish the remote accepted, waiting for [`Publish::forward`](crate::Publish::forward)
/// to relay a client's messages to it. Dropping it closes the connection.
///
/// Build it with [`Client::forward`].
pub struct Forward<S = Conn> {
	wire: Wire<S>,
	remote: rtmp::Publisher,
	/// The remote failed, or a write to it was cut short: set before each write and cleared
	/// once it completes, so after a write a timeout dropped midway every later one is
	/// refused instead of queueing behind it.
	failed: bool,
}

/// The kind of RTMP message carried on a publish stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageKind {
	/// FLV audio tag body (RTMP message type 8).
	Audio,
	/// FLV video tag body (RTMP message type 9).
	Video,
	/// AMF0 script data payload (e.g. `onMetaData`, `onCaptionInfo`), sent as RTMP message type 18.
	Data,
}

/// One RTMP message received from a [`Published`](crate::Published) stream or sent to a
/// [`Forward`] or [`Importer`](crate::Importer).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Message {
	/// What kind of RTMP message this is.
	pub kind: MessageKind,
	/// Raw RTMP message payload bytes as sent on the wire.
	pub data: Bytes,
	/// RTMP message timestamp in milliseconds.
	pub timestamp: u32,
}

impl Message {
	/// Build an RTMP publish message from its kind, payload bytes, and millisecond timestamp.
	pub fn new(kind: MessageKind, data: Bytes, timestamp: u32) -> Self {
		Self { kind, data, timestamp }
	}

	/// Whether this is a coded video keyframe (H.264 or any enhanced-RTMP codec), on any of its tracks.
	pub fn is_video_keyframe(&self) -> bool {
		self.kind == MessageKind::Video && matches!(flv::Packet::video(&self.data), Some(flv::Packet::Keyframe))
	}

	/// Whether this is an audio or video sequence header, the codec configuration sent ahead of the media.
	pub fn is_sequence_header(&self) -> bool {
		let packet = match self.kind {
			MessageKind::Audio => flv::Packet::audio(&self.data),
			MessageKind::Video => flv::Packet::video(&self.data),
			MessageKind::Data => None,
		};
		matches!(packet, Some(flv::Packet::SequenceHeader(_)))
	}

	/// What a publishing client sent, or `None` for its unpublish.
	pub(crate) fn received(message: server::Message) -> Option<Self> {
		let (kind, data, timestamp) = match message {
			server::Message::Audio { data, timestamp } => (MessageKind::Audio, data, timestamp),
			server::Message::Video { data, timestamp } => (MessageKind::Video, data, timestamp),
			server::Message::Data { data, timestamp } => (MessageKind::Data, data, timestamp),
			_ => return None,
		};
		Some(Self::new(kind, data, timestamp.value))
	}
}

impl<S: Stream> Forward<S> {
	/// Relay one [`Message`], its payload and timestamp unchanged.
	///
	/// Call [`flush`](Self::flush) after sending a message or batch so buffering transports
	/// such as TLS push the bytes onto the wire.
	pub async fn send(&mut self, message: &Message) -> Result<()> {
		self.check()?;
		let timestamp = RtmpTimestamp::new(message.timestamp);
		let data = message.data.clone();
		match message.kind {
			MessageKind::Audio => self.remote.send_audio(data, timestamp),
			MessageKind::Video => self.remote.send_video(data, timestamp),
			MessageKind::Data => self.remote.send_data(data, timestamp),
		}
		.map_err(crate::wire::rtmp)?;
		self.failed = true;
		self.wire.write(self.remote.io()).await?;
		self.failed = false;
		Ok(())
	}

	/// Read the remote's next input, which [`flush`](Self::flush) acts on. Cancel-safe, so it can race other futures in a `select!`.
	/// Returns an error if the remote closes the connection, or if the previous read's
	/// input was not flushed yet, so a remote cannot queue replies without bound.
	pub async fn read(&mut self) -> Result<()> {
		let result = self.input().await;
		self.failed |= result.is_err();
		result
	}

	async fn input(&mut self) -> Result<()> {
		if !self.remote.io().wants_read() {
			return Err(crate::Error::Session(
				"the RTMP forward was read again before its input was flushed".into(),
			));
		}
		match self.wire.read(self.remote.io()).await? {
			true => Ok(()),
			false => Err(crate::Error::Session("remote closed the forwarded publish".into())),
		}
	}

	/// Answer what [`read`](Self::read) took (acknowledgements, pings), failing on a
	/// status that ends the publish, then flush everything written so far, since a TLS
	/// stream can hold the tail of a record until flushed.
	pub async fn flush(&mut self) -> Result<()> {
		self.check()?;
		self.failed = true;
		answer(&mut self.wire, &mut self.remote).await?;
		self.failed = false;
		Ok(())
	}

	/// Refuse to write once the remote failed or a write was cut short.
	fn check(&self) -> Result<()> {
		match self.failed {
			true => Err(crate::Error::Session("the RTMP forward already failed".into())),
			false => Ok(()),
		}
	}

	/// Hand the remote what the transport already holds, such as a TLS record's tail, before
	/// closing. Nothing more is written: a remote that failed is closed at once, and a queued
	/// reply could follow one cut short.
	pub async fn close(mut self) {
		if !self.failed {
			let _ = kio::clock::timeout(crate::server::HANDSHAKE_TIMEOUT, self.wire.stream.flush()).await;
		}
	}

	/// Unpublish at the remote (`deleteStream`) and shut down the transport cleanly.
	pub async fn finish(mut self) -> Result<()> {
		self.check()?;
		let mut io = self.remote.finish(self.wire.elapsed()).map_err(crate::wire::rtmp)?;
		self.wire.flush(&mut io).await?;
		self.wire.stream.shutdown().await?;
		Ok(())
	}
}

/// Which command we're waiting on the remote to accept.
#[derive(Clone, Copy)]
enum Direction {
	Publish,
	Play,
}

impl std::fmt::Display for Direction {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Direction::Publish => "publish",
			Direction::Play => "play",
		})
	}
}

/// An active pull: the moq-mux FLV importer publishing into the origin. Mirrors the
/// server's publisher; [`Self::close`] or dropping it unannounces the path, and
/// [`Self::finish`] hands back the finished broadcast to linger on.
struct Publisher {
	importer: FlvImport,
	// Finished at a clean end, so the finished broadcast keeps serving the catalog.
	catalog: moq_mux::catalog::Producer,
	metadata: crate::metadata::Dropped,
	// Announces the path under this pull's fresh identity, so pulling again replaces it rather
	// than resuming into it. Closing its broadcast retracts it before the importer's fill clone drops.
	route: moq_net::origin::Route,
	media_deadline: kio::clock::Instant,
}

impl Publisher {
	fn new(origin: &origin::Producer, path: &str, config: moq_mux::catalog::Config) -> crate::Result<Self> {
		let route = origin
			.route(path, moq_net::origin::RouteOptions::default())
			.inspect_err(|err| tracing::debug!(%path, %err, "RTMP broadcast could not be published"))?;
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), config)?;
		let mut importer = FlvImport::new(route.broadcast().clone(), catalog.reserve());

		// Feed the FLV file header once up front; media tags follow per message.
		importer.decode(&flv::file_header())?;
		Ok(Self {
			importer,
			catalog,
			metadata: crate::metadata::Dropped::new(path),
			media_deadline: kio::clock::Instant::now().saturating_add(crate::server::PUBLISH_IDLE_TIMEOUT),
			route,
		})
	}

	fn push(&mut self, tag_type: u8, timestamp: u32, body: &Bytes) -> anyhow::Result<()> {
		self.media_deadline = kio::clock::Instant::now().saturating_add(crate::server::PUBLISH_IDLE_TIMEOUT);
		flv::import(&mut self.importer, tag_type, timestamp, body)
	}

	/// Declare the rates an `onMetaData` message states, returning whether `data` was one with any.
	/// Not media, so it leaves the deadline alone.
	fn describe(&mut self, timestamp: u32, data: &[u8]) -> anyhow::Result<bool> {
		let Some(rates) = crate::metadata::parse(data) else {
			return Ok(false);
		};
		flv::import(&mut self.importer, flv::TAG_SCRIPT, timestamp, &rates.script())?;
		Ok(true)
	}

	/// Flush any buffered media and finish every track, the catalog included, keeping the
	/// finished broadcast up for `linger`.
	fn finish(self, linger: Duration) -> crate::Result<moq_mux::Linger<impl Sized>> {
		let Self {
			importer,
			mut catalog,
			route,
			..
		} = self;
		let importer = importer.finish()?;
		catalog.finish()?;
		let broadcast = route.broadcast().clone();
		Ok(moq_mux::Linger::new([broadcast], (importer, catalog, route), linger))
	}

	/// Flush any buffered media and finish the catalog, then end the broadcast so the origin unannounces it at once.
	fn close(mut self) -> crate::Result<()> {
		// Held until the broadcast closes, so the route retracts before the tracks drop.
		let _importer = self.importer.finish()?;
		self.catalog.finish()?;
		self.route.broadcast().close();
		Ok(())
	}
}

#[cfg(test)]
mod policy_test;

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;

	fn live_url() -> Url {
		"rtmp://127.0.0.1/live".parse().unwrap()
	}

	#[test]
	fn target_derives_tc_url_without_the_key() {
		let parse = |url: &str| Target::parse(&url.parse().unwrap());
		let t = parse("rtmps://ingest.example.com/live2").unwrap();
		assert!(t.secure);
		assert_eq!((t.port, t.app.as_str()), (443, "live2"));
		assert_eq!(t.tc_url, "rtmps://ingest.example.com/live2");
		let t = parse("rtmp://[::1]:1936/live").unwrap();
		assert_eq!(t.port, 1936);
		assert_eq!(t.tc_url, "rtmp://[::1]:1936/live");
		assert_eq!(parse("rtmp://h/live").unwrap().port, 1935);
		// Ingests often display their server URL with a trailing slash.
		assert_eq!(parse("rtmps://h/rtmp/").unwrap().tc_url, "rtmps://h/rtmp");
		for bad in [
			"rtmp://h/live/key",
			"rtmp://h/",
			"http://h/live",
			"rtmp://u:p@h/live",
			"rtmp://h/live?k=v",
		] {
			assert!(parse(bad).is_err(), "{bad}");
		}
	}

	/// Serve RTMPS on `localhost` with a fresh identity, returning the listener and
	/// that identity's fingerprint.
	async fn rtmps_server() -> (Server, String) {
		let identity = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
		let fingerprint = identity.fingerprint().to_string();
		let mut listen = moq_tokio::tls::Listen::default();
		listen.identity = Some(identity);
		let config = listen.server_config(vec![]).unwrap();
		let server = Server::bind("127.0.0.1:0".parse().unwrap())
			.await
			.unwrap()
			.with_tls(crate::Tls::Optional(config));
		(server, fingerprint)
	}

	fn pinned(fingerprint: String) -> std::sync::Arc<rustls::ClientConfig> {
		let mut tls = moq_tokio::tls::Connect::default();
		tls.fingerprint = vec![fingerprint];
		std::sync::Arc::new(tls.build().unwrap())
	}

	#[tokio::test]
	async fn connect_dials_rtmps_and_advertises_tc_url() {
		kio::clock::host_time(); // real RTMP over TCP
		let (mut server, fingerprint) = rtmps_server().await;
		let port = server.local_addr().unwrap().port();
		let url: Url = format!("rtmps://localhost:{port}/live").parse().unwrap();
		// The server yields a request at play, so the dial goes on to pull.
		let dial = tokio::spawn(async move {
			let client = Client::connect(Connect::new(url).with_tls(pinned(fingerprint))).await?;
			let origin = moq_tokio::origin::spawn();
			client
				.pull(Pull::new("cam0", &origin, moq_net::Path::from_static("cam0")))
				.await
		});

		let request = tokio::select! {
			request = server.accept() => request,
			result = dial => panic!("dial ended first: {:?}", result.unwrap()),
		};
		assert_eq!(
			request.tc_url(),
			Some(format!("rtmps://localhost:{port}/live").as_str())
		);
		drop(request);
	}

	#[tokio::test]
	async fn connect_refuses_an_untrusted_certificate() {
		kio::clock::host_time(); // real RTMP over TCP
		let (mut server, _) = rtmps_server().await;
		let port = server.local_addr().unwrap().port();
		let url: Url = format!("rtmps://localhost:{port}/live").parse().unwrap();
		let other = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
		let dial = Client::connect(Connect::new(url.clone()).with_tls(pinned(other.fingerprint().to_string())));
		let accept = async { kio::clock::timeout(Duration::from_secs(5), server.accept()).await };
		tokio::select! {
			result = dial => assert!(result.is_err()),
			_ = accept => panic!("an untrusted dial reached the RTMP connect"),
		}
		assert!(
			Client::connect(Connect::new(url)).await.is_err(),
			"rtmps:// without TLS config"
		);
	}

	use crate::server::{Export, Import, Request, Server};

	/// A broadcast with one AVC keyframe at `live/cam0` and its tracks finished, with the
	/// importer that keeps them listed and the catalog to finish it with.
	fn source(
		origin: &origin::Producer,
	) -> (
		moq_net::origin::Route,
		moq_mux::catalog::Producer,
		moq_mux::container::flv::Finished,
	) {
		let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
		vseq.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
		vseq.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
		let mut vframe = vec![0x17, 0x01, 0x00, 0x00, 0x00];
		vframe.extend_from_slice(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);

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
		(broadcast, catalog, importer.finish().unwrap())
	}

	/// Resolve `live/cam0` on `origin` to push it.
	async fn exported(origin: origin::Consumer) -> moq_mux::Source {
		let broadcast = origin.request("live/cam0", None).await.unwrap();
		moq_mux::Source::new(origin, broadcast)
	}

	/// A clean end crosses an RTMP hop in both directions: a finished export unpublishes,
	/// so the server it pushes to lingers, and a server whose play completes lets a pull
	/// linger. Each lingering side serves its finished copy for its linger.
	#[tokio::test(start_paused = true)]
	async fn a_finished_broadcast_lingers_across_rtmp() {
		let peer = "127.0.0.1:1935".parse().unwrap();
		let linger = Duration::from_secs(10);
		let lingering = |linger| {
			let mut ingest = moq_mux::Ingest::default();
			ingest.linger = linger;
			ingest
		};
		for push in [true, false] {
			let upstream = moq_tokio::origin::spawn();
			let downstream = moq_tokio::origin::spawn();
			let (broadcast, mut catalog, importer) = source(&upstream);
			let (client_io, server_io) = tokio::io::duplex(64 * 1024);

			// The server ingests a push into `downstream`, or plays `upstream` out to a pull.
			let (served, pulled) = (upstream.consume(), downstream.clone());
			let ingest = downstream.clone();
			let server = tokio::spawn(async move {
				match Request::handshake(server_io, peer).await.unwrap().unwrap() {
					Request::Publish(publish) => publish
						.accept(Import {
							publisher: &ingest,
							broadcast: moq_net::Path::from_static("live/cam0"),
							ingest: lingering(linger),
						})
						.await
						.unwrap(),
					Request::Play(play) => play
						.accept(Export::new(&served, moq_net::Path::from_static("live/cam0")))
						.await
						.unwrap(),
				}
			});
			let origin = upstream.consume();
			let client = tokio::spawn(async move {
				let client = Client::with_stream(client_io, &live_url()).await.unwrap();
				match push {
					true => client.publish(Push::new("cam0", exported(origin).await)).await.unwrap(),
					false => client
						.pull(Pull {
							stream_key: "cam0",
							publisher: &pulled,
							broadcast: moq_net::Path::from_static("live/cam0"),
							ingest: lingering(linger),
						})
						.await
						.unwrap(),
				}
			});

			let consumer = downstream.consume();
			let copy = consumer
				.follow("live/cam0", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			// The catalog goes out once the keyframe landed, so the copy holds media to linger with.
			let mut listed = copy.track("catalog.json").unwrap().subscribe(None).await.unwrap();
			assert!(listed.recv_group().await.unwrap().is_some());

			let start = kio::clock::now();
			catalog.finish().unwrap();
			broadcast.broadcast().close();
			drop(importer);
			let (lingering, done) = match push {
				true => (server, client),
				false => (client, server),
			};
			done.await.unwrap();
			assert!(!copy.is_closed(), "push={push}: the copy lingers");
			lingering.await.unwrap();
			assert_eq!(start.elapsed(), linger, "push={push}");
			assert!(copy.is_closed());
		}
	}

	/// Accepting a push, pulling a play, and opening an importer each give the publisher the
	/// ingest's `live_edges` in place of the caller's budget, which `None` keeps.
	#[tokio::test(start_paused = true)]
	async fn every_ingest_applies_its_live_edge_limit() {
		let peer = "127.0.0.1:1935".parse().unwrap();
		let path = || moq_net::Path::from_static("live/cam0");
		let wait = Duration::from_secs(1);
		let bounded = moq_mux::Ingest::default();
		let mut inherited = moq_mux::Ingest::default();
		inherited.live_edges = None;
		for (ingest, push) in [
			(&bounded, true),
			(&bounded, false),
			(&inherited, true),
			(&inherited, false),
		] {
			let upstream = moq_tokio::origin::spawn();
			let downstream = moq_tokio::origin::spawn().with_live_edges(Some(0));
			let (_broadcast, _catalog, _importer) = source(&upstream);
			let (client_io, server_io) = tokio::io::duplex(64 * 1024);

			let (served, publisher, config) = (upstream.consume(), downstream.clone(), ingest.clone());
			let server = tokio::spawn(async move {
				match Request::handshake(server_io, peer).await.unwrap().unwrap() {
					Request::Publish(publish) => {
						let mut import = Import::new(&publisher, path());
						import.ingest = config;
						publish.accept(import).await
					}
					Request::Play(play) => play.accept(Export::new(&served, path())).await,
				}
			});
			let (origin, publisher, config) = (upstream.consume(), downstream.clone(), ingest.clone());
			let client = tokio::spawn(async move {
				let client = Client::with_stream(client_io, &live_url()).await.unwrap();
				match push {
					true => client.publish(Push::new("cam0", exported(origin).await)).await,
					false => {
						let mut pull = Pull::new("cam0", &publisher, path());
						pull.ingest = config;
						client.pull(pull).await
					}
				}
			});
			let kept = cached(&downstream.consume(), "live/cam0", wait).await;
			assert_eq!(kept, ingest.live_edges.is_some(), "push {push}");
			server.abort();
			client.abort();
		}
		for ingest in [bounded, inherited] {
			let origin = moq_tokio::origin::spawn().with_live_edges(Some(0));
			let applied = ingest.live_edges.is_some();
			let mut import = Import::new(&origin, path());
			import.ingest = ingest;
			let mut importer = import.open().unwrap();
			let mut header = vec![0x17, 0x00, 0x00, 0x00, 0x00];
			header.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
			header.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
			let keyframe = vec![0x17, 0x01, 0, 0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
			for data in [header, keyframe] {
				importer
					.push(&Message::new(MessageKind::Video, data.into(), 0))
					.unwrap();
			}
			let kept = cached(&origin.consume(), "live/cam0", wait).await;
			assert_eq!(kept, applied, "an opened importer");
		}
	}

	/// Whether the publisher at `path` still caches its catalog and its first rendition's newest group
	/// once it settles, looked for until `wait`. With a budget of nothing, each frame written sheds
	/// what the other tracks hold.
	async fn cached(origin: &moq_net::origin::Consumer, path: &str, wait: Duration) -> bool {
		async fn first(broadcast: &moq_net::broadcast::Consumer, name: &str) -> Option<bytes::Bytes> {
			let mut track = broadcast.track(name).ok()?.subscribe(None).await.ok()?;
			let frame = track.recv_group().await.ok()??.read_frame().await.ok()??;
			Some(frame.payload)
		}
		let probe = async {
			let broadcast = origin.follow(path, None).ok()?.available().await.ok()??;
			kio::clock::sleep(Duration::from_millis(300)).await;
			let listed = first(&broadcast, hang::Catalog::DEFAULT_NAME).await?;
			let catalog = hang::Catalog::<()>::from_slice(&listed).unwrap();
			let mut names = catalog.video.renditions.keys().chain(catalog.audio.renditions.keys());
			first(&broadcast, names.next()?).await
		};
		matches!(kio::clock::timeout(wait, probe).await, Ok(Some(_)))
	}

	/// A server that answers the publish or play with `_error` fails the client with
	/// that error's code and description, not with the server closing afterwards.
	#[tokio::test(start_paused = true)]
	async fn a_rejected_request_reports_its_code_and_description() {
		let peer = "127.0.0.1:1935".parse().unwrap();
		for push in [true, false] {
			let (client_io, server_io) = tokio::io::duplex(64 * 1024);
			let server = tokio::spawn(async move {
				match Request::handshake(server_io, peer).await.unwrap().unwrap() {
					Request::Publish(publish) => publish.reject("no ingest here").await.unwrap(),
					Request::Play(play) => play.reject("no ingest here").await.unwrap(),
				}
			});

			let upstream = moq_tokio::origin::spawn();
			let client = Client::with_stream(client_io, &live_url()).await.unwrap();
			let err = match push {
				true => {
					let (_broadcast, _catalog, _importer) = source(&upstream);
					client
						.publish(Push::new("cam0", exported(upstream.consume()).await))
						.await
				}
				false => {
					client
						.pull(Pull::new("cam0", &upstream, moq_net::Path::from_static("live/cam0")))
						.await
				}
			}
			.unwrap_err()
			.to_string();
			let expected = match push {
				true => "rtmp publish rejected by remote: NetStream.Publish.Denied: no ingest here",
				false => "rtmp play rejected by remote: NetStream.Play.Failed: no ingest here",
			};
			assert!(err.ends_with(expected), "push={push}: {err}");
			server.await.unwrap();
		}
	}

	/// Contains `needle` somewhere in `haystack`.
	fn contains(haystack: &[u8], needle: &[u8]) -> bool {
		haystack.windows(needle.len()).any(|window| window == needle)
	}

	/// A push stays on the identity it resolved: a publisher taking over the path never reaches
	/// the remote, so the push never splices in another timeline or codec state, and it fails
	/// once its identity's route dies.
	#[tokio::test(start_paused = true)]
	async fn a_push_stays_on_its_identity_until_the_route_dies() {
		const OLD_IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21, 0x00];
		const OLD_DELTA: &[u8] = &[0x41, 0x9a, 0x02, 0x03];
		const NEW_IDR: &[u8] = &[0x65, 0x99, 0x99, 0x99, 0x99];
		let publish = |origin: &origin::Producer, identity: &moq_net::Identity, idr: &[u8]| {
			let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
			vseq.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
			vseq.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
			let mut vframe = vec![0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, idr.len() as u8];
			vframe.extend_from_slice(idr);
			let route = origin
				.route(
					"live/cam0",
					moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0),
				)
				.unwrap();
			let catalog =
				moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), moq_mux::catalog::Config::default())
					.unwrap();
			let mut importer = FlvImport::new(route.broadcast().clone(), catalog.reserve());
			importer.decode(&flv::file_header()).unwrap();
			importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vseq)).unwrap();
			importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vframe)).unwrap();
			(route, importer, catalog)
		};

		let upstream = moq_tokio::origin::spawn();
		let downstream = moq_tokio::origin::spawn();
		let (old_route, mut old, old_catalog) = publish(&upstream, &moq_net::Identity::random(), OLD_IDR);
		let (client_io, server_io) = tokio::io::duplex(64 * 1024);
		let ingest = downstream.clone();
		let server = tokio::spawn(async move {
			let Some(Request::Publish(publish)) = Request::handshake(server_io, "127.0.0.1:1935".parse().unwrap())
				.await
				.unwrap()
			else {
				panic!("expected a publish request");
			};
			let _ = publish
				.accept(Import::new(&ingest, moq_net::Path::from_static("live/cam0")))
				.await;
		});
		let origin = upstream.consume();
		let pushed = tokio::spawn(async move {
			let client = Client::with_stream(client_io, &live_url()).await.unwrap();
			client.publish(Push::new("cam0", exported(origin).await)).await
		});

		// Read what reaches the remote back out as FLV.
		let consumer = downstream.consume();
		let copy = consumer
			.follow("live/cam0", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let source = moq_mux::Source::new(consumer, copy);
		let catalog = source
			.catalog::<()>(moq_mux::catalog::CatalogFormat::default())
			.await
			.unwrap();
		let mut remote = FlvExport::new(source, catalog);
		let mut received = Vec::new();
		let mut until = async |needle: &[u8]| {
			while !contains(&received, needle) {
				let chunk = remote.next().await.unwrap().expect("the remote copy ended");
				received.extend_from_slice(&chunk);
			}
		};
		until(OLD_IDR).await;

		let identity = moq_net::Identity::random();
		let mut identities = upstream.consume().follow("live/cam0", identity.clone()).unwrap();
		let (_new_route, _new, _new_catalog) = publish(&upstream, &identity, NEW_IDR);
		kio::clock::timeout(Duration::from_secs(5), identities.available())
			.await
			.expect("the new publisher takes over")
			.unwrap()
			.expect("the new publisher serves");

		let mut delta = vec![0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, OLD_DELTA.len() as u8];
		delta.extend_from_slice(OLD_DELTA);
		old.decode(&flv::tag(flv::TAG_VIDEO, 40, &delta)).unwrap();
		until(OLD_DELTA).await;
		assert!(!contains(&received, NEW_IDR), "the push left its identity");

		drop(old);
		drop(old_catalog);
		drop(old_route);
		assert!(pushed.await.unwrap().is_err(), "the push ended cleanly");
		server.abort();
	}

	/// Loopback: dial the crate's own server and pull a broadcast the server plays
	/// out of a populated origin. Exercises the client handshake, connect, play
	/// request, and the receive -> FLV-demux -> republish path end to end.
	#[tokio::test]
	async fn pull_round_trips_a_broadcast() {
		kio::clock::host_time(); // real RTMP over TCP
		// A minimal AVC sequence header + keyframe, published into the server's origin
		// via the FLV importer so the played-back stream carries a catalog + frames.
		let avcc = {
			let sps = [0x67u8, 0x42, 0xc0, 0x1f];
			let mut out = vec![0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, sps.len() as u8];
			out.extend_from_slice(&sps);
			out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
			out
		};
		let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
		vseq.extend_from_slice(&avcc);
		let mut vframe = vec![0x17, 0x01, 0x00, 0x00, 0x00];
		vframe.extend_from_slice(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);

		let server_origin = moq_tokio::origin::spawn();
		let broadcast = server_origin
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

		// Run the crate's own server, serving the one play request from that origin.
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();
		let consumer = server_origin.consume();
		let server_task = tokio::spawn(async move {
			let request = server.accept().await;
			assert_eq!(request.tc_url(), Some(format!("rtmp://{addr}/live").as_str()));
			let Request::Play(play) = request else {
				panic!("expected a play request");
			};
			play.accept(Export::new(&consumer, moq_net::Path::from_static("live/cam0")))
				.await
				.unwrap();
		});

		// Client: dial, connect(`live`), play(`cam0`), republish into our own origin.
		let client_origin = moq_tokio::origin::spawn();
		let announced = client_origin.consume();
		let pull_origin = client_origin.clone();
		let pull = tokio::spawn(async move {
			let url = format!("rtmp://{addr}/live").parse().unwrap();
			let client = Client::connect(Connect::new(url)).await.unwrap();
			client
				.pull(Pull::new(
					"cam0",
					&pull_origin,
					moq_net::Path::from_static("pulled/cam0"),
				))
				.await
				.unwrap();
		});

		// The republished broadcast should show up in the client's origin.
		let broadcast = announced
			.follow("pulled/cam0", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();

		// It should carry a hang catalog track (proof the FLV demux produced real
		// media on the far side): subscribe to it and read one catalog frame.
		let mut catalog_track = broadcast
			.track("catalog.json")
			.expect("catalog track")
			.subscribe(None)
			.await
			.expect("subscribe catalog")
			.ordered();
		let mut group = kio::clock::timeout(Duration::from_secs(5), catalog_track.next_group())
			.await
			.expect("catalog read timed out")
			.expect("catalog read")
			.expect("a catalog group");
		let frame = group
			.read_frame()
			.await
			.expect("catalog read")
			.expect("a catalog frame");
		assert!(!frame.payload.is_empty(), "pulled broadcast should carry a catalog");

		pull.abort();
		server_task.abort();
	}
}
