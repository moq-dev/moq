//! Connect to peers and manage MoQ sessions.

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use url::Url;

use crate::auth::{MoqCredential, MoqGrantConsumer, MoqTokenWatch};
use crate::bandwidth::MoqAllocator;
use crate::consumer::MoqBroadcastConsumer;
use crate::error::MoqError;
use crate::ffi::{Poisonable, Task};
use crate::origin::{MoqOriginConsumer, MoqOriginProducer};
use crate::server::MoqTransport;

/// The origins a MoQ session uses for its two directions.
///
/// `Separate` keeps publishing and consuming isolated. Missing sides are materialized as
/// distinct fresh origins. `Shared` intentionally wires both directions to one origin.
#[derive(Clone, uniffi::Enum)]
pub enum MoqSessionOrigins {
	/// Use one origin for each direction, creating a fresh origin for missing sides.
	Separate {
		/// The origin whose broadcasts are published to the peer.
		#[uniffi(default = None)]
		publish: Option<Arc<MoqOriginProducer>>,
		/// The origin that receives broadcasts consumed from the peer.
		#[uniffi(default = None)]
		consume: Option<Arc<MoqOriginProducer>>,
	},
	/// Use one origin for both publishing and consuming.
	Shared {
		/// The origin shared by both directions.
		origin: Arc<MoqOriginProducer>,
	},
}

impl Default for MoqSessionOrigins {
	fn default() -> Self {
		Self::Separate {
			publish: None,
			consume: None,
		}
	}
}

impl MoqSessionOrigins {
	/// Fill missing per-direction origins from a server's configured origins.
	pub(crate) fn inherit(self, fallback: &Self) -> Self {
		match self {
			Self::Shared { .. } => self,
			Self::Separate { publish, consume } => {
				let (fallback_publish, fallback_consume) = match fallback {
					Self::Shared { origin } => (Some(origin.clone()), Some(origin.clone())),
					Self::Separate { publish, consume } => (publish.clone(), consume.clone()),
				};
				Self::Separate {
					publish: publish.or(fallback_publish),
					consume: consume.or(fallback_consume),
				}
			}
		}
	}
}

/// A duration bound that uses the native default, a value, or no bound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum MoqBound {
	/// Use the native default.
	#[default]
	Default,
	/// Use this duration as the bound.
	Duration {
		/// The duration to use.
		value: Duration,
	},
	/// Disable the bound.
	Unlimited,
}

impl MoqBound {
	pub(crate) fn resolve(self) -> Option<moq_tokio::cli::Bound> {
		match self {
			Self::Default => None,
			Self::Duration { value } => Some(value.into()),
			Self::Unlimited => Some(moq_tokio::cli::Bound::NONE),
		}
	}
}

/// Configuration for [`MoqClient::new`], mirroring moq-tokio's client config.
///
/// The generated binding constructor requires `timeout`, `tls`, `quic`, `websocket`, `mode`, and `origins`.
/// Use [`moq_client_defaults`] for a complete native configuration, then change only what you
/// need.
#[derive(Clone, Default, uniffi::Record)]
pub struct MoqClientConfig {
	/// Local UDP address to bind, e.g. `0.0.0.0:0`. Null binds an ephemeral dual-stack port.
	#[uniffi(default = None)]
	pub bind: Option<String>,
	/// Protocol versions to offer, most preferred first, spelled like `moq-lite-03`.
	/// Empty offers every supported version; [`moq_versions`] lists them.
	#[uniffi(default = [])]
	pub versions: Vec<String>,
	/// Credentials each session's dials present. A caller-configured URL carrying `?jwt=` cannot
	/// be combined with a non-empty list. Peer-supplied GOAWAY redirects may carry their own
	/// `?jwt=` alongside these credentials. Each token after the first widens the session's grant.
	/// Replace a session's tokens through [`MoqSession::tokens`].
	#[uniffi(default = [])]
	pub tokens: Vec<String>,
	/// How long one connect may take, dial and handshake together. `Default` uses the native
	/// default, `Duration` sets a value (zero is refused), and `Unlimited` removes the local bound.
	pub timeout: MoqBound,
	/// Happy Eyeballs: how long before the next resolved address is also dialed. 0 dials
	/// every address at once.
	#[uniffi(default = None)]
	pub race: Option<Duration>,
	/// Happy Eyeballs: how long IPv4 waits for the full DNS answer.
	#[uniffi(default = None)]
	pub resolution_delay: Option<Duration>,
	/// Certificate trust and the mTLS identity.
	pub tls: MoqClientTls,
	/// QUIC transport tuning.
	pub quic: MoqQuicConfig,
	/// The WebSocket fallback, raced against QUIC for networks that block UDP.
	pub websocket: MoqWebSocketConfig,
	/// Whether to connect once or redial with the nested reconnect policy.
	pub mode: MoqReconnectMode,
	/// How long a session must stay up to count as healthy. Null uses 1 second. Zero is refused.
	/// This threshold also decides whether a short session counts as a failed attempt and resets
	/// the retry delay and timeout window.
	#[uniffi(default = None)]
	pub healthy: Option<Duration>,
	/// Your own `name/version` product tokens, space-separated, advertised in SETUP ahead of
	/// moq-ffi's: `my-app/1.0` advertises `my-app/1.0 moq-ffi/0.4.12 moq-net-rs/0.3.10`.
	#[uniffi(default = None)]
	pub implementation: Option<String>,
	/// The origins used to publish and consume broadcasts.
	pub origins: MoqSessionOrigins,
}

/// How a client handles a session ending or a peer's GOAWAY.
#[derive(Clone, Debug, uniffi::Enum)]
pub enum MoqReconnectMode {
	/// Redial with the configured pacing and handover policy.
	Redial {
		/// Retry pacing.
		backoff: MoqBackoff,
		/// GOAWAY handover policy.
		goaway: MoqHandover,
		/// Handling for a GOAWAY without a redirect.
		restart: MoqRestart,
	},
	/// Connect once and end when the session ends.
	Once,
}

impl Default for MoqReconnectMode {
	fn default() -> Self {
		Self::Redial {
			backoff: MoqBackoff::default(),
			goaway: MoqHandover::default(),
			restart: MoqRestart::Redial,
		}
	}
}

/// How a client follows a URI named by a peer's GOAWAY.
#[derive(Clone, Copy, Debug, Default, uniffi::Enum)]
pub enum MoqRedirect {
	/// Follow only a URI on the current host.
	#[default]
	SameHost,
	/// Follow the URI, including a host change.
	Follow,
	/// Ignore a URI and redial the configured targets.
	Ignore,
}

/// How long a predecessor remains while its replacement starts.
#[derive(Clone, Debug, Default, uniffi::Record)]
pub struct MoqHandover {
	/// How to handle the URI in GOAWAY.
	pub redirect: MoqRedirect,
	/// Maximum handover duration. Null uses 10 seconds.
	#[uniffi(default = None)]
	pub handover: Option<Duration>,
}

/// How a GOAWAY without a URI restarts a peer.
#[derive(Clone, Copy, Debug, Default, uniffi::Enum)]
pub enum MoqRestart {
	/// Redial the same addresses immediately.
	#[default]
	Redial,
	/// Redial once while the old session drains.
	Handoff,
}

/// A PEM certificate chain and private key used for mTLS or server identity.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqTlsKeyPair {
	/// Path to the PEM certificate chain.
	pub cert: String,
	/// Path to the matching PEM private key.
	pub key: String,
}

/// The peer certificate trust policy.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum MoqClientTrust {
	/// Verify against the platform roots.
	#[default]
	System,
	/// Verify against custom root certificates.
	Roots {
		/// One or more PEM root certificate paths, read when the client is built.
		roots: Vec<String>,
		/// Also trust the platform roots.
		system: bool,
	},
	/// Pin the peer certificate, including self-signed certificates.
	Fingerprints {
		/// One or more hex SHA-256 fingerprints as returned by `MoqServer.cert_fingerprints`.
		hashes: Vec<String>,
	},
	/// Skip verification. For local development only.
	Insecure,
}

/// Certificate trust and the optional mTLS identity for a [`MoqClientConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MoqClientTls {
	/// How to verify the server certificate.
	pub trust: MoqClientTrust,
	/// Client credentials to present for mutual TLS.
	#[uniffi(default = None)]
	pub identity: Option<MoqTlsKeyPair>,
	/// Override the URL host for certificate verification and SNI.
	#[uniffi(default = None)]
	pub host_name: Option<String>,
}

/// QUIC transport tuning, mirroring moq-tokio's QUIC config. The WebSocket fallback takes only
/// `max_streams`, `idle_timeout`, and `ping_interval`.
///
/// `Default` bounds use each transport's native default, which [`moq_idle_timeout_defaults`]
/// reports; `Duration` sets one value for both transports and `Unlimited` removes the local
/// bound. `gso` and `mtu_discovery` leave the choice to the backend.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MoqQuicConfig {
	/// Cap on the concurrent QUIC streams the peer may open toward this endpoint, and on those
	/// this endpoint opens; 0 is refused. Lowering it to limit the peer also holds back the groups
	/// this endpoint publishes; only moq-tokio and moq-relay can limit the two apart, with
	/// `max_local_streams`.
	///
	/// MoQ opens a stream per group, and for a subscriber those arrive from the peer, so an
	/// endpoint subscribing to many tracks wants this raised.
	#[uniffi(default = None)]
	pub max_streams: Option<u64>,
	/// How long an idle connection survives before it is dropped. `Default` keeps each transport's
	/// own default, which [`moq_idle_timeout_defaults`] reports. `Duration` governs the WebSocket
	/// fallback too, and `Unlimited` removes the local bound. Zero is refused.
	pub idle_timeout: MoqBound,
	/// PING interval; 0 is refused. Null derives it from the effective idle timeout.
	#[uniffi(default = None)]
	pub ping_interval: Option<Duration>,
	/// UDP generic segmentation offload: batches sends into one syscall.
	#[uniffi(default = None)]
	pub gso: Option<bool>,
	/// Path MTU discovery: probes for the largest packet size the path allows.
	#[uniffi(default = None)]
	pub mtu_discovery: Option<bool>,
	/// The congestion control algorithm, KBR when null.
	#[uniffi(default = None)]
	pub congestion_control: Option<Arc<MoqCongestionControl>>,
	/// Directory, which must exist, to write qlog traces into.
	#[uniffi(default = None)]
	pub qlog: Option<String>,
	/// Danger: write TLS session secrets to the file `SSLKEYLOGFILE` names, for decrypting a
	/// capture. Null is off; on without `SSLKEYLOGFILE` fails `new`.
	#[uniffi(default = None)]
	pub keylog: Option<bool>,
}

/// The congestion control algorithm for a QUIC connection.
///
/// An immutable object rather than an enum, so a new algorithm joins as a constructor without
/// breaking callers that switch over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqCongestionControl(moq_tokio::quic::CongestionControl);

#[uniffi::export]
impl MoqCongestionControl {
	/// KBR, the default: BBR v3 that also steps down when a lossless capacity drop builds a
	/// queue, read from the round trip time.
	#[uniffi::constructor]
	pub fn kbr() -> Arc<Self> {
		Arc::new(Self(moq_tokio::quic::CongestionControl::Kbr))
	}

	/// BBR v3 without KBR's step-down: keeps queues short and the send rate steady enough for
	/// an encoder to track.
	#[uniffi::constructor]
	pub fn bbr() -> Arc<Self> {
		Arc::new(Self(moq_tokio::quic::CongestionControl::Bbr))
	}

	/// CUBIC: chases throughput, so the send rate sawtooths.
	#[uniffi::constructor]
	pub fn cubic() -> Arc<Self> {
		Arc::new(Self(moq_tokio::quic::CongestionControl::Cubic))
	}

	/// No congestion control and no pacing, for tests and controlled links.
	#[uniffi::constructor]
	pub fn unlimited() -> Arc<Self> {
		Arc::new(Self(moq_tokio::quic::CongestionControl::Unlimited))
	}
}

impl TryFrom<MoqQuicConfig> for moq_tokio::quic::Config {
	type Error = MoqError;

	fn try_from(config: MoqQuicConfig) -> Result<Self, MoqError> {
		let mut quic = Self::default();
		quic.max_streams = config.max_streams;
		// moq-tokio refuses a zero idle timeout or PING interval itself.
		quic.idle_timeout = config.idle_timeout.resolve();
		quic.ping_interval = config.ping_interval.map(Into::into);
		quic.gso = config.gso;
		quic.mtu_discovery = config.mtu_discovery;
		quic.congestion_control = config.congestion_control.map(|algorithm| algorithm.0.clone());
		quic.qlog = config.qlog.map(Into::into);
		quic.keylog = config
			.keylog
			.filter(|enabled| *enabled)
			.map(|_| std::env::var_os("SSLKEYLOGFILE").unwrap_or_default().into());
		Ok(quic)
	}
}

/// The WebSocket fallback for a [`MoqClientConfig`], raced against QUIC for `http(s)` URLs.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MoqWebSocketConfig {
	/// Race WebSocket against QUIC.
	Enabled {
		/// QUIC head start. Null uses the native default and zero starts both together.
		#[uniffi(default = None)]
		delay: Option<Duration>,
	},
	/// Dial only QUIC for HTTP(S) URLs.
	Disabled,
}

impl Default for MoqWebSocketConfig {
	fn default() -> Self {
		Self::Enabled { delay: None }
	}
}

/// Retry pacing for the automatic reconnect.
///
/// Until the peer has accepted a session's credential or drained a session with a GOAWAY,
/// a failed dial or a closed session, such as a refused credential, ends the connection with
/// its error rather than retrying, unless the relay closed it with `TOO_MANY_REQUESTS`. On
/// versions without a credential answer, [`MoqClientConfig::healthy`] decides when uptime
/// establishes the session and whether a short session counts as a failed attempt. The delay
/// starts at `initial`, multiplies by `multiplier` after
/// each failed attempt, and caps at `max`.
/// After `timeout` of consecutive failures the connection gives up for good. Each null field
/// uses moq-tokio's default: 200ms, x2, 5s, and no give-up. Zero means zero: retry at once, or
/// give up at the first failure.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MoqBackoff {
	/// Delay before the first reconnect attempt. 0 retries at once.
	#[uniffi(default = None)]
	pub initial: Option<Duration>,
	/// Multiplier applied to the delay after each failure. 0 or 1 keeps it constant.
	#[uniffi(default = None)]
	pub multiplier: Option<u32>,
	/// Maximum delay between reconnect attempts. The default uses 5s, and zero retries at once.
	pub max: MoqBound,
	/// Time spent retrying before giving up. Null never gives up, and 0 gives up at the
	/// first failure.
	#[uniffi(default = None)]
	pub timeout: Option<Duration>,
}

impl MoqBackoff {
	/// Set each field given on moq-tokio's `backoff`, leaving the rest at their defaults.
	pub(crate) fn apply(self, backoff: &mut moq_tokio::connection::Backoff) -> Result<(), MoqError> {
		if let Some(initial) = self.initial {
			backoff.initial = Some(initial.into());
		}
		if let Some(multiplier) = self.multiplier {
			backoff.multiplier = multiplier;
		}
		backoff.max = self.max.resolve();
		backoff.timeout = self.timeout.map(Into::into);
		Ok(())
	}
}

#[cfg(test)]
pub(crate) fn redial_mode(backoff: MoqBackoff) -> MoqReconnectMode {
	MoqReconnectMode::Redial {
		backoff,
		goaway: MoqHandover::default(),
		restart: MoqRestart::Redial,
	}
}

/// What sessions opened through this crate advertise in SETUP: the caller's `prefix`, then
/// moq-ffi, then its core.
pub(crate) fn implementation(prefix: Option<&str>) -> Result<String, MoqError> {
	let core = format!("moq-ffi/{} {}", env!("CARGO_PKG_VERSION"), moq_net::IMPLEMENTATION);
	let Some(prefix) = prefix else {
		return Ok(core);
	};
	// An empty token or stray whitespace would corrupt the list every peer splits on spaces.
	if prefix
		.split(' ')
		.any(|token| token.is_empty() || token.contains(|c: char| c.is_whitespace() || c.is_control()))
	{
		return Err(MoqError::Config {
			reason: format!("implementation must be space-separated product tokens: {prefix:?}"),
		});
	}
	Ok(format!("{prefix} {core}"))
}

/// The settings a default [`MoqClientConfig`] dials with, for a settings UI to show.
///
/// Dialing with it behaves the same as the default. Knobs whose default depends on the backend
/// (`quic.gso`, `quic.mtu_discovery`, `quic.congestion_control`) stay null,
/// as do the ones that are off by default. `quic.idle_timeout` stays null too, since its default
/// differs per transport and a set value governs both: [`moq_idle_timeout_defaults`] reports each.
#[uniffi::export]
pub fn moq_client_defaults() -> MoqClientConfig {
	let connect = moq_tokio::connect::Config::default();
	let resolved = connect.resolve();
	let websocket = connect.websocket.resolve();
	let backoff = connect.backoff;
	let quic = moq_tokio::quic::Config::default().resolve();

	MoqClientConfig {
		timeout: resolved
			.timeout
			.map(|value| MoqBound::Duration { value })
			.unwrap_or(MoqBound::Unlimited),
		race: Some(resolved.race),
		resolution_delay: Some(resolved.resolution_delay),
		quic: MoqQuicConfig {
			max_streams: Some(quic.max_streams),
			// Unset: QUIC and the WebSocket fallback each keep their own default.
			idle_timeout: MoqBound::Default,
			// Unset: derived from the idle timeout the peers negotiate.
			ping_interval: quic.ping_interval,
			..Default::default()
		},
		websocket: if websocket.enabled {
			MoqWebSocketConfig::Enabled {
				delay: Some(websocket.delay),
			}
		} else {
			MoqWebSocketConfig::Disabled
		},
		mode: MoqReconnectMode::Redial {
			backoff: MoqBackoff {
				initial: Some(backoff.initial()),
				multiplier: Some(backoff.multiplier),
				max: backoff
					.max()
					.map(|value| MoqBound::Duration { value })
					.unwrap_or(MoqBound::Unlimited),
				timeout: backoff.timeout(),
			},
			goaway: MoqHandover {
				redirect: MoqRedirect::SameHost,
				handover: Some(Duration::from_secs(10)),
			},
			restart: MoqRestart::Redial,
		},
		healthy: Some(Duration::from_secs(1)),
		..Default::default()
	}
}

/// The idle timeout each transport uses while `MoqQuicConfig::idle_timeout` is null.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqIdleTimeouts {
	/// Over QUIC.
	pub quic: Duration,
	/// Over QMux (WebSocket, TCP, TLS, and Unix sockets).
	pub qmux: Duration,
}

/// The idle timeout each transport defaults to, for a settings UI to show without setting
/// `MoqQuicConfig::idle_timeout`, which would apply one value to both.
#[uniffi::export]
pub fn moq_idle_timeout_defaults() -> MoqIdleTimeouts {
	MoqIdleTimeouts {
		quic: moq_tokio::quic::DEFAULT_IDLE_TIMEOUT,
		qmux: moq_tokio::quic::DEFAULT_QMUX_IDLE_TIMEOUT,
	}
}

/// The protocol versions offered by default, most preferred first, spelled the way
/// `MoqClientConfig::versions` takes them.
///
/// Work-in-progress versions are omitted, since they are only offered when pinned by name.
#[uniffi::export]
pub fn moq_versions() -> Vec<String> {
	moq_net::Versions::default().iter().map(ToString::to_string).collect()
}

/// Parse protocol version names, as `MoqClientConfig::versions` and
/// `MoqServerConfig::versions` spell them.
pub(crate) fn parse_versions(versions: &[String]) -> Result<Vec<moq_net::Version>, MoqError> {
	versions
		.iter()
		.map(|version| version.parse().map_err(|message| MoqError::Config { reason: message }))
		.collect()
}

fn parse_token(token: String) -> Result<moq_net::auth::Token, MoqError> {
	token
		.try_into()
		.map_err(|err: moq_net::auth::EmptyToken| MoqError::Config {
			reason: err.to_string(),
		})
}

fn parse_tokens(tokens: Vec<String>) -> Result<Vec<moq_net::auth::Token>, MoqError> {
	tokens.into_iter().map(parse_token).collect()
}

/// Native QUIC/WebTransport client state: the configured endpoint and the wired origins.
struct Client {
	client: moq_tokio::Client,
	origins: MoqSessionOrigins,
}

impl Client {
	fn new(config: MoqClientConfig) -> Result<Self, MoqError> {
		let _guard = crate::ffi::enter();

		let mut client = moq_tokio::client::Config::default();
		client.implementation = Some(implementation(config.implementation.as_deref())?);
		let connect = &mut client.connect;
		if let Some(bind) = config.bind {
			let bind = bind.parse().map_err(|err| MoqError::Config {
				reason: format!("invalid bind address {bind}: {err}"),
			})?;
			connect.bind = Some(bind);
		}
		connect.version = parse_versions(&config.versions)?;
		let tokens = parse_tokens(config.tokens)?;
		connect.timeout = config.timeout.resolve();
		connect.race = config.race.map(Into::into);
		connect.resolution_delay = config.resolution_delay.map(Into::into);

		let tls = config.tls;
		match tls.trust {
			MoqClientTrust::System => connect.tls.system_roots = Some(true),
			MoqClientTrust::Roots { roots, system } => {
				if roots.is_empty() {
					return Err(MoqError::Config {
						reason: "tls roots cannot be empty".into(),
					});
				}
				connect.tls.root = roots.into_iter().map(Into::into).collect();
				connect.tls.system_roots = Some(system);
			}
			MoqClientTrust::Fingerprints { hashes } => {
				if hashes.is_empty() {
					return Err(MoqError::Config {
						reason: "tls fingerprints cannot be empty".into(),
					});
				}
				connect.tls.fingerprint = hashes;
			}
			MoqClientTrust::Insecure => connect.tls.insecure = Some(true),
		}
		if let Some(identity) = tls.identity {
			connect.tls.cert = Some(identity.cert.into());
			connect.tls.key = Some(identity.key.into());
		}
		connect.tls.host_name = tls.host_name;

		match config.websocket {
			MoqWebSocketConfig::Enabled { delay } => {
				connect.websocket.enabled = Some(true);
				connect.websocket.delay = delay.map(Into::into);
			}
			MoqWebSocketConfig::Disabled => connect.websocket.enabled = Some(false),
		}

		let mode = config.mode.clone();
		if let MoqReconnectMode::Redial { backoff, goaway, .. } = &mode {
			backoff.clone().apply(&mut connect.backoff)?;
			connect.goaway.redirect = match goaway.redirect {
				MoqRedirect::Follow => moq_tokio::connection::Redirect::Follow,
				MoqRedirect::SameHost => moq_tokio::connection::Redirect::SameHost,
				MoqRedirect::Ignore => moq_tokio::connection::Redirect::Ignore,
			};
			connect.goaway.handover = goaway.handover.map(Into::into);
		}
		client.healthy = config.healthy;

		client.quic = config.quic.try_into()?;

		// Building the endpoint here, not at connect, is what surfaces an unreadable
		// certificate or an unreadable mTLS identity from `new`.
		let client = client
			.init()
			.map_err(|err| MoqError::Config {
				reason: format!("{err}"),
			})?
			.with_reconnect(!matches!(mode, MoqReconnectMode::Once))
			.with_restart(match mode {
				MoqReconnectMode::Redial {
					restart: MoqRestart::Handoff,
					..
				} => moq_tokio::Restart::Handoff,
				_ => moq_tokio::Restart::Redial,
			})
			.with_credentials(tokens);

		Ok(Self {
			client,
			origins: config.origins,
		})
	}

	/// Start a connection's first dial, with the origins its session will serve.
	fn dial(&self, url: Url) -> Dialing {
		// Materialize both origin sides so the session can publish/subscribe and the FFI can
		// always hand back a publish/consume origin.
		let (publish, subscribe) = crate::origin::resolve_pair(&self.origins);

		let connecting = self
			.client
			.clone()
			.with_publisher(&publish.inner)
			.with_subscriber(subscribe.inner.clone())
			.connect(url);
		Dialing {
			connecting,
			publish,
			subscribe,
		}
	}
}

/// A first dial in flight, and the origins its session will serve.
struct Dialing {
	connecting: moq_tokio::Connecting,
	publish: crate::origin::Origin,
	subscribe: crate::origin::Origin,
}

/// The error of a client connection: its first dial's, or the terminal error once established.
///
/// A session that ended carries
/// a [`moq_net::Error`], and stringifying that into `Connect` would both lose the
/// variant a caller can match on and claim the dial failed when it had succeeded.
/// A server-accepted session reports its close the same way.
///
/// A local stop is not a failure at all, so it maps to `Closed`, which is what the
/// bindings' `is_shutdown` recognizes. `state_changed()` reaches this path whenever
/// another handle shuts the connection down underneath it, and reporting that as a
/// connect error would make every lifecycle watcher treat an expected teardown as a
/// broken connection.
// scan:allow(error-branch, edge): maps errors to the bindings' errors
pub(crate) fn map_closed_error(err: moq_tokio::Error) -> MoqError {
	match err {
		moq_tokio::Error::UrlJwtWithTokens => MoqError::Config {
			reason: "a caller-configured URL carrying ?jwt= cannot be combined with tokens or dials".into(),
		},
		moq_tokio::Error::Panic => MoqError::Task {
			reason: "background task panicked".into(),
		},
		moq_tokio::Error::Stopped => MoqError::Closed,
		// A peer's session/stream code stays structured. HTTP 401/403 are a
		// connect-time rejection, not a protocol code, and land below.
		moq_tokio::Error::MoqNet(err) => err.into(),
		err => match err.connect_error() {
			Some(moq_tokio::ConnectError::Unauthorized) => MoqError::Unauthorized,
			Some(moq_tokio::ConnectError::Forbidden) => MoqError::Forbidden,
			_ => connect_failure(&err),
		},
	}
}

/// A connection attempt that failed: [`MoqError::Refused`] when moq-tokio says every later one
/// repeats it, else [`MoqError::Connect`].
pub(crate) fn connect_failure(err: &moq_tokio::Error) -> MoqError {
	let reason = err.to_string();
	match err.retry() {
		moq_net::Retry::Never => MoqError::Refused { reason },
		_ => MoqError::Connect { reason },
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn maps_native_auth_connect_errors() {
		assert!(matches!(
			map_closed_error(moq_tokio::ConnectError::Unauthorized.into()),
			MoqError::Unauthorized
		));
		assert!(matches!(
			map_closed_error(moq_tokio::ConnectError::Forbidden.into()),
			MoqError::Forbidden
		));
	}

	#[test]
	fn maps_url_jwt_with_tokens_to_config() {
		assert!(matches!(
			map_closed_error(moq_tokio::Error::UrlJwtWithTokens),
			MoqError::Config { .. }
		));
	}

	/// Every failure answers the same retry through the binding as moq-tokio gave it.
	#[test]
	fn a_connect_failure_keeps_its_retry_verdict() {
		use crate::error::MoqRetry;
		use moq_tokio::Error;

		let unanswered = || Error::ConnectTimeout(std::time::Duration::from_secs(1));
		let undialable = || Error::NoBackend("no transport dials this URL");
		let race = |quic, websocket| Error::TransportRace {
			quic: Arc::new(quic),
			websocket: Arc::new(websocket),
		};
		let answered = |status| {
			Error::from(moq_tokio::websocket::Error::Connect {
				message: format!("HTTP {status}"),
				status: Some(status),
			})
		};
		let refused = [
			Error::PinnedRedirect,
			Error::RefusedRedirect("https://elsewhere".into()),
			undialable(),
			race(undialable(), undialable()),
			answered(404),
		];
		let retryable = [
			unanswered(),
			Error::ConnectFailed,
			Error::Io(Arc::new(std::io::ErrorKind::ConnectionRefused.into())),
			race(undialable(), unanswered()),
			answered(503),
		];
		for err in &refused {
			assert!(matches!(connect_failure(err), MoqError::Refused { .. }), "{err:?}");
		}
		for err in &retryable {
			assert!(matches!(connect_failure(err), MoqError::Connect { .. }), "{err:?}");
		}

		let others = [
			Error::Panic,
			Error::Stopped,
			moq_tokio::ConnectError::Unauthorized.into(),
			moq_tokio::ConnectError::Forbidden.into(),
			moq_net::Error::Version.into(),
			moq_net::Error::from(moq_net::SessionError::TooManyRequests).into(),
		];
		for err in refused.into_iter().chain(retryable).chain(others) {
			let verdict = match err.retry() {
				moq_net::Retry::Same => MoqRetry::Same,
				moq_net::Retry::Reroute => MoqRetry::Reroute,
				_ => MoqRetry::Never,
			};
			let message = format!("{err:?}");
			assert_eq!(map_closed_error(err).retry(), verdict, "{message}");
		}
	}

	/// A session that ended must report the close, not a dial failure. Auth
	/// rejections keep their dedicated variants, which is what `is_auth` reads in
	/// every binding, but everything else keeps the `moq_net::Error` a caller can
	/// match on instead of being flattened into a `Connect` string.
	#[test]
	fn maps_closed_errors_without_flattening_the_reason() {
		match map_closed_error(moq_net::Error::from(moq_net::SessionError::Unknown(7)).into()) {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, crate::error::MoqErrorScope::Session);
				assert_eq!(protocol.code, 7);
				assert_eq!(protocol.kind, crate::error::MoqProtocolKind::Unknown);
			}
			other => panic!("expected Protocol Unknown(7), got {other:?}"),
		}
		// A clean close is the session's own cancel, a shutdown; a stream's CANCELLED is a
		// peer's code like any other.
		let clean = map_closed_error(moq_net::Error::Session(moq_net::SessionError::Cancel).into());
		assert!(matches!(clean, MoqError::Closed), "got {clean:?}");
		assert!(clean.is_shutdown());
		assert!(matches!(
			map_closed_error(moq_net::Error::Stream(moq_net::StreamError::Cancel).into()),
			MoqError::Protocol { .. }
		));

		// A local stop is an expected teardown, not a failed connection: the bindings'
		// `is_shutdown` reads `Closed`, and `Connect` would read as a broken dial.
		assert!(matches!(map_closed_error(moq_tokio::Error::Stopped), MoqError::Closed));

		// HTTP auth still wins. A protocol Unauthorized is a structured Protocol error
		// (kind Unauthorized), not this HTTP 401 variant.
		assert!(matches!(
			map_closed_error(moq_tokio::ConnectError::Unauthorized.into()),
			MoqError::Unauthorized
		));
		match map_closed_error(moq_net::Error::from(moq_net::SessionError::Unauthorized).into()) {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.kind, crate::error::MoqProtocolKind::Unauthorized);
				assert_eq!(protocol.code, 0x2);
			}
			other => panic!("expected Protocol Unauthorized, got {other:?}"),
		}
		assert!(matches!(
			map_closed_error(moq_tokio::ConnectError::Forbidden.into()),
			MoqError::Forbidden
		));

		// A session close keeps its 0x18 code; a refused request's expiry has none.
		match map_closed_error(moq_net::Error::from(moq_net::SessionError::Expired).into()) {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.kind, crate::error::MoqProtocolKind::Expired);
				assert_eq!(protocol.code, 0x18);
			}
			other => panic!("expected Protocol Expired, got {other:?}"),
		}
		assert!(matches!(
			map_closed_error(moq_net::Error::Expired.into()),
			MoqError::Expired
		));
	}

	/// `new` is where a bad value surfaces, rather than at the first connect.
	#[test]
	fn new_rejects_invalid_config() {
		let bind = MoqClientConfig {
			bind: Some("not-an-address".into()),
			..Default::default()
		};
		assert!(matches!(MoqClient::new(bind), Err(MoqError::Config { .. })));

		let version = MoqClientConfig {
			versions: vec!["moq-lite-99".into()],
			..Default::default()
		};
		assert!(matches!(MoqClient::new(version), Err(MoqError::Config { .. })));

		let missing = MoqClientConfig {
			tls: MoqClientTls {
				trust: MoqClientTrust::Roots {
					roots: vec!["/nonexistent/root.pem".into()],
					system: false,
				},
				..Default::default()
			},
			..Default::default()
		};
		assert!(matches!(MoqClient::new(missing), Err(MoqError::Config { .. })));

		let empty = MoqClientConfig {
			tokens: vec![String::new()],
			..Default::default()
		};
		assert!(matches!(MoqClient::new(empty), Err(MoqError::Config { .. })));

		for prefix in ["", " app/1", "app/1 ", "app/1  lib/2", "app/1\tlib/2", "app/1\n"] {
			let implementation = MoqClientConfig {
				implementation: Some(prefix.into()),
				..Default::default()
			};
			assert!(
				matches!(MoqClient::new(implementation), Err(MoqError::Config { .. })),
				"{prefix:?}"
			);
		}
	}

	#[test]
	fn setting_tokens_refuses_an_empty_token() {
		let tokens = MoqTokens {
			inner: moq_net::auth::Tokens::new(Vec::new()),
		};
		tokens.set(vec!["a".into(), "b".into()]).unwrap();
		assert!(matches!(tokens.set(vec![String::new()]), Err(MoqError::Config { .. })));
	}

	/// The first connect resolves to the dial's error rather than a session that later closes.
	#[tokio::test]
	async fn connect_returns_the_first_dial_error() {
		let client = MoqClient::new(MoqClientConfig::default()).unwrap();
		// Port 1 needs root to bind, so nothing listens and TCP refuses at once.
		let err = client
			.connect("tcp://127.0.0.1:1/".into())
			.await
			.err()
			.expect("nothing listens on port 1");
		assert!(matches!(err, MoqError::Connect { .. }), "{err:?}");
	}

	#[tokio::test]
	async fn connect_rejects_caller_url_jwt_with_tokens() {
		let client = MoqClient::new(MoqClientConfig {
			tokens: vec!["configured".into()],
			..Default::default()
		})
		.unwrap();
		for url in ["https://127.0.0.1:1/?jwt=", "https://127.0.0.1:1/?jwt=caller"] {
			let err = client.connect(url.into()).await.err().expect("URL jwt must be refused");
			assert!(matches!(err, MoqError::Config { .. }), "{err:?}");
		}
	}

	/// A URL no transport dials fails for good, so a caller stops redialing it.
	#[tokio::test]
	async fn connect_refuses_a_url_no_transport_dials() {
		let client = MoqClient::new(MoqClientConfig::default()).unwrap();
		let err = client
			.connect("gopher://127.0.0.1:1/".into())
			.await
			.err()
			.expect("nothing dials gopher");
		assert!(matches!(err, MoqError::Refused { .. }), "{err:?}");
		assert_eq!(err.retry(), crate::error::MoqRetry::Never);
	}

	#[test]
	fn new_accepts_the_defaults_and_known_versions() {
		MoqClient::new(MoqClientConfig::default()).unwrap();
		MoqClient::new(MoqClientConfig {
			bind: Some("127.0.0.1:0".into()),
			versions: vec!["moq-lite-03".into()],
			tokens: vec!["credential".into()],
			mode: MoqReconnectMode::Once,
			..Default::default()
		})
		.unwrap();
	}
}

/// Dials a [`MoqSession`] with the configuration it was built from.
///
/// [`connect`](Self::connect) may be called again for another session until
/// [`cancel`](Self::cancel).
#[derive(uniffi::Object)]
pub struct MoqClient {
	task: Task<Client>,
}

#[uniffi::export]
impl MoqClient {
	/// Create a client from `config`, failing on any value it cannot use.
	#[uniffi::constructor]
	pub fn new(config: MoqClientConfig) -> Result<Arc<Self>, MoqError> {
		let client = Client::new(config)?;
		Ok(Arc::new(Self {
			task: Task::new(client),
		}))
	}

	/// Connect, resolving once the first session is established.
	///
	/// The first connect fails fast: it returns the error if none of the peer's addresses yields
	/// a session, or the peer closes the one it accepted before establishing it (accepting its
	/// credential or draining it with a GOAWAY, or, on moq-lite 03/04, which never answer it,
	/// staying up 1s), as a relay refusing a credential does. It is never retried, so an app
	/// started before its relay is reachable calls this again. Only a relay out of capacity
	/// (`TOO_MANY_REQUESTS`) is redialed with backoff, unless [`MoqClientConfig::mode`] is
	/// [`MoqReconnectMode::Once`].
	///
	/// Once established, the session reconnects with backoff when the transport drops (unless
	/// [`MoqReconnectMode::Once`] is set), and broadcasts consumed through it ride out the gap.
	/// Read [`MoqSession::state`] and wait with [`MoqSession::state_changed`] for reconnects;
	/// [`MoqSession::closed`] waits for the terminal result.
	///
	/// Both origin sides are always accessible via [`MoqSession::publish`] and
	/// [`MoqSession::consume`], without the caller constructing a [`MoqOriginProducer`].
	///
	/// Cancelling this call, or the client, stops the dial.
	pub async fn connect(&self, url: String) -> Result<Arc<MoqSession>, MoqError> {
		let url = Url::parse(&url)?;
		let dialing = self.task.run(|state| async move { Ok(state.dial(url)) }).await?;
		// Awaited outside the client's lock, so connects on one client dial side by side.
		let connection = self
			.task
			.unlocked(async { dialing.connecting.await.map_err(map_closed_error) })
			.await?;
		Ok(Arc::new(MoqSession::connected(
			connection,
			dialing.publish,
			dialing.subscribe,
		)))
	}

	/// Cancel all current and future `connect()` calls.
	///
	/// Terminal: the client's configuration and wired origins are released here, not when the
	/// handle is, so this client can't dial again.
	pub fn cancel(&self) {
		self.task.cancel();
	}
}

/// The credentials a native client session presents, replaceable while it runs.
///
/// Returned by [`MoqSession::tokens`], seeded from [`MoqClientConfig::tokens`].
#[derive(uniffi::Object)]
pub struct MoqTokens {
	inner: moq_net::auth::Tokens,
}

#[uniffi::export]
impl MoqTokens {
	/// Replace the credentials every dial presents, such as before the current ones expire.
	///
	/// A caller-configured URL carrying `?jwt=` cannot be combined with a non-empty list.
	/// This does not check that: the next dial of such a URL ends the session with `Config`. The
	/// first token is the connection credential, and each other one widens the grant over in-band
	/// AUTH. A peer-supplied GOAWAY redirect's own non-empty `?jwt=` is the connection credential
	/// instead, and then every token rides AUTH. The next dial presents them, and a live session
	/// that supports in-band AUTH presents them at once, withdrawing each replaced token once its
	/// replacements are answered, even when one is refused.
	pub fn set(&self, tokens: Vec<String>) -> Result<(), MoqError> {
		self.inner.set(parse_tokens(tokens)?);
		Ok(())
	}

	/// Follow one token without presenting it. An unconfigured token stays pending unless
	/// it was dialed or its grant is still held. An empty token errors with `Config`.
	pub fn watch(&self, token: String) -> Result<Arc<MoqTokenWatch>, MoqError> {
		Ok(Arc::new(MoqTokenWatch::new(&self.inner, &parse_token(token)?)))
	}

	/// Wait for the peer's first verdict on the tokens the last [`set`](Self::set) newly
	/// presented: `Ok` once each is granted, in band or as a later dial's connection credential.
	///
	/// A moq-transport request can succeed under the previous grant, so a replacement may
	/// wait until the next dial.
	///
	/// A token the set kept counts only once refused, and nothing is re-checked after the
	/// answer. The peer's refusal is a [`MoqError::Protocol`] carrying its code,
	/// [`MoqError::Unsupported`] when the session cannot carry an in-band token, and the
	/// connection's end, such as a refused dial, is its close reason.
	pub async fn answered(&self) -> Result<(), MoqError> {
		crate::ffi::run(self.inner.answered()).await
	}
}

/// A snapshot of connection statistics for a [`MoqSession`].
///
/// Each field is `None` when the transport backend doesn't report that metric (native QUIC
/// reports all of them), or when it isn't yet
/// available (e.g. `estimated_send_rate_bps` before the congestion controller has a window). A `None` is
/// not the same as a zero value.
#[derive(uniffi::Record)]
pub struct MoqConnectionStats {
	/// Smoothed round-trip time.
	pub rtt: Option<Duration>,
	/// Estimated send bandwidth from the congestion controller, in bits per second.
	pub estimated_send_rate_bps: Option<u64>,
	/// Total bytes sent, including retransmissions and overhead.
	pub bytes_sent: Option<u64>,
	/// Total bytes received, including duplicates and overhead.
	pub bytes_received: Option<u64>,
	/// Total bytes lost (detected via retransmission or acknowledgement).
	pub bytes_lost: Option<u64>,
	/// Total datagrams sent.
	pub packets_sent: Option<u64>,
	/// Total datagrams received.
	pub packets_received: Option<u64>,
	/// Total datagrams detected as lost.
	pub packets_lost: Option<u64>,
	/// The protocol version the connection negotiated, spelled like
	/// [`MoqClientConfig::versions`]. Sampled with the rest, so a reconnect can't pair one
	/// connection's version with another's numbers.
	#[uniffi(default = None)]
	pub version: Option<String>,
	/// Total datagrams received for a subscription with no datagram track: one the session
	/// doesn't know, has ended, or whose answer it hasn't received. `None` on a version
	/// without datagrams: moq-transport and moq-lite before 05.
	#[uniffi(default = None)]
	pub datagrams_unrouted: Option<u64>,
}

impl MoqConnectionStats {
	fn new(stats: moq_net::session::Stats, version: Option<moq_net::Version>) -> Self {
		Self {
			rtt: stats.rtt.map(crate::ffi::duration),
			estimated_send_rate_bps: stats.estimated_send_rate.map(moq_net::bandwidth::Rate::as_bps),
			bytes_sent: stats.bytes_sent,
			bytes_received: stats.bytes_received,
			bytes_lost: stats.bytes_lost,
			packets_sent: stats.packets_sent,
			packets_received: stats.packets_received,
			packets_lost: stats.packets_lost,
			version: version.map(|version| version.to_string()),
			datagrams_unrouted: stats.datagrams_unrouted,
		}
	}
}

/// Where a connection is in its lifecycle, with the data that phase carries.
#[derive(Debug, uniffi::Enum)]
pub enum MoqConnectionPhase {
	/// No session has connected yet.
	Connecting {
		/// The latest failed dial, or none before the first one fails.
		failure: Option<MoqError>,
	},
	/// A session is serving: its peer accepted the credential, or on moq-lite 03/04, which
	/// never answer it, the session stayed up 1s. A refused session never reaches this phase.
	Connected {
		/// The live session's negotiated version, spelled like `moq-lite-03`.
		version: String,
	},
	/// No session is serving while a native connection redials.
	Disconnected {
		/// Why nothing serves: the last session's close reason or the latest failed dial.
		failure: Option<MoqError>,
	},
	/// The old session serves while its replacement dials.
	Migrating {
		/// The serving session's negotiated version.
		version: String,
		/// The replacement's latest failed dial.
		failure: Option<MoqError>,
	},
	/// The connection has stopped for good.
	Closed {
		/// The terminal error, or none after a local close.
		failure: Option<MoqError>,
	},
	/// A phase this version of the bindings cannot name yet.
	Unknown,
}

/// One coherent connection lifecycle observation.
#[derive(Debug, uniffi::Record)]
pub struct MoqConnectionState {
	/// An opaque revision to pass back to `state_changed` on this session.
	pub revision: u64,
	/// How many sessions have connected, including replacements.
	pub connects: u64,
	/// The current lifecycle phase and its data.
	pub phase: MoqConnectionPhase,
}

impl MoqConnectionState {
	fn observed(revision: u64, state: moq_tokio::connection::Observation) -> Self {
		use moq_tokio::connection::Phase;
		let failure = |failure: Option<moq_tokio::Error>| failure.map(map_closed_error);
		Self {
			revision,
			connects: state.connects,
			phase: match state.phase {
				Phase::Connecting { failure: err, .. } => MoqConnectionPhase::Connecting { failure: failure(err) },
				Phase::Connected { version, .. } => MoqConnectionPhase::Connected {
					version: version.to_string(),
				},
				Phase::Disconnected { failure: err, .. } => MoqConnectionPhase::Disconnected { failure: failure(err) },
				Phase::Migrating {
					version, failure: err, ..
				} => MoqConnectionPhase::Migrating {
					version: version.to_string(),
					failure: failure(err),
				},
				Phase::Closed { failure: err, .. } => MoqConnectionPhase::Closed { failure: failure(err) },
				_ => MoqConnectionPhase::Unknown,
			},
		}
	}
}

/// Keep the bindings' single opaque revision local to this session. One cursor advances
/// under the lock, so simultaneous foreign waiters see the same revision for the same
/// observation, even when two consecutive failures have identical diagnostics.
struct Lifecycle {
	watch: moq_tokio::connection::Watch,
	latest: moq_tokio::connection::Observation,
	revision: u64,
}

impl Lifecycle {
	fn new(connection: &moq_tokio::Connection) -> Self {
		let mut watch = connection.monitor().lifecycle();
		Self {
			latest: watch.current(),
			watch,
			revision: 1,
		}
	}

	fn refresh(&mut self, waiter: &kio::Waiter) -> Poll<moq_tokio::Result<()>> {
		self.watch.poll_changed(waiter).map_ok(|next| {
			self.latest = next;
			self.revision += 1;
		})
	}

	fn state(&mut self) -> MoqConnectionState {
		// The last observation stays readable after the cursor reports its terminal error.
		let _ = self.refresh(&kio::Waiter::noop());
		MoqConnectionState::observed(self.revision, self.latest.clone())
	}

	fn poll_changed(&mut self, waiter: &kio::Waiter, after: u64) -> Poll<Result<MoqConnectionState, MoqError>> {
		if self.revision != after {
			return Poll::Ready(Ok(self.state()));
		}
		self.refresh(waiter)
			.map_ok(|()| MoqConnectionState::observed(self.revision, self.latest.clone()))
			.map_err(map_closed_error)
	}
}

/// What backs a [`MoqSession`]: a client connection (a loop that may redial), or a
/// server-accepted session (one transport; the peer redialing yields a fresh `accept()`).
#[derive(Clone)]
enum Inner {
	Connection(moq_tokio::Connection, Arc<std::sync::Mutex<Lifecycle>>),
	Session(Accepted),
}

#[derive(Clone)]
struct Accepted {
	session: moq_net::Session,
	transport: MoqTransport,
}

impl std::ops::Deref for Accepted {
	type Target = moq_net::Session;
	fn deref(&self) -> &Self::Target {
		&self.session
	}
}

impl Accepted {
	fn state(&self) -> MoqConnectionState {
		let (revision, phase) = match self.poll_closed(&kio::Waiter::noop()) {
			std::task::Poll::Pending => (
				0,
				MoqConnectionPhase::Connected {
					version: self.session.version().to_string(),
				},
			),
			std::task::Poll::Ready(error) => (
				1,
				MoqConnectionPhase::Closed {
					failure: Some(error.into()),
				},
			),
		};
		MoqConnectionState {
			revision,
			connects: 1,
			phase,
		}
	}

	async fn closed<T>(&self) -> Result<T, MoqError> {
		Err(self.session.closed().await.into())
	}

	async fn close(self) -> Result<(), MoqError> {
		let result = self.session.close().await;
		result.map_err(Into::into)
	}
}

/// An owned drain; dropping its waiter or the foreign session cannot cancel it.
#[derive(Clone)]
struct Shutdown {
	result: kio::Consumer<Option<Result<(), MoqError>>>,
	task: crate::ffi::Background,
}

impl Shutdown {
	async fn finished(&self) -> Result<(), MoqError> {
		// Publish a background panic before reading the channel it dropped.
		self.task.finished().await?;
		// The drain is a root child, so its wake must not run the host's continuation there.
		crate::ffi::host(self.result.wait(|result| match &**result {
			Some(result) => std::task::Poll::Ready(result.clone()),
			None => std::task::Poll::Pending,
		}))
		.await
		.map_err(|_| MoqError::Cancelled)?
	}
}

/// How this handle ended the session, which decides what a requested drain reports.
enum Ending {
	Open,
	/// [`MoqSession::cancel`] aborted the session; `drain` records a later [`MoqSession::shutdown`],
	/// which reports `err` rather than racing the abort.
	Cancelled {
		err: MoqError,
		drain: bool,
	},
	/// [`MoqSession::shutdown`] started a drain; `cancelled` records a later
	/// [`MoqSession::cancel`], which interrupts it once.
	Draining {
		shutdown: Shutdown,
		cancelled: bool,
	},
}

/// A connection that exchanges broadcasts with a peer.
#[derive(uniffi::Object)]
pub struct MoqSession {
	inner: Inner,
	ending: std::sync::Mutex<Ending>,
	/// Serializes `closed()` calls; holds its own `Inner` clone
	/// so a parked `closed()` doesn't block the rest of the surface.
	closed: Task<Inner>,
	publisher: Arc<MoqOriginProducer>,
	consumer: Arc<MoqOriginConsumer>,
	/// One allocator for the session. Every [`allocator`](Self::allocator) handle
	/// clones it, so they share one reservation registry.
	allocator: Arc<MoqAllocator>,
}

impl MoqSession {
	/// Wrap a client connection (see [`MoqClient::connect`]).
	pub(crate) fn connected(
		connection: moq_tokio::Connection,
		publish: crate::origin::Origin,
		subscribe: crate::origin::Origin,
	) -> Self {
		let lifecycle = Arc::new(std::sync::Mutex::new(Lifecycle::new(&connection)));
		Self::build(Inner::Connection(connection, lifecycle), publish, subscribe)
	}

	/// Wrap a server-accepted session (see `MoqServer::accept`).
	pub(crate) fn accepted(
		session: moq_net::Session,
		transport: MoqTransport,
		publish: crate::origin::Origin,
		subscribe: crate::origin::Origin,
	) -> Self {
		Self::build(Inner::Session(Accepted { session, transport }), publish, subscribe)
	}

	fn mint_allocator(inner: &Inner) -> moq_net::bandwidth::Allocator {
		match inner {
			// Persistent across reconnects: `None` while disconnected, then a grant
			// again on the next connection. Reservations survive the gap.
			Inner::Connection(connection, _) => connection.allocator(),
			Inner::Session(session) => session.allocator(),
		}
	}

	fn build(inner: Inner, publish: crate::origin::Origin, subscribe: crate::origin::Origin) -> Self {
		// Eagerly wrap the wired origin sides so each publish()/consume()
		// call hands back the same Arc. `publish` is published into; `subscribe`
		// is where the remote's broadcasts land (read via its consumer view).
		let publisher = Arc::new(MoqOriginProducer::from_inner(publish));
		let consumer = Arc::new(MoqOriginConsumer::from_inner(subscribe));
		let allocator = Arc::new(MoqAllocator::new(Self::mint_allocator(&inner)));
		Self {
			inner: inner.clone(),
			ending: std::sync::Mutex::new(Ending::Open),
			closed: Task::new(inner.clone()),
			publisher,
			consumer,
			allocator,
		}
	}

	async fn watch<T: Send>(
		&self,
		future: impl std::future::Future<Output = Result<T, MoqError>> + Send,
	) -> Result<T, MoqError> {
		self.publisher
			.inner()
			.driver
			.watch(self.consumer.driver.supervise(future))
			.await
	}

	/// Abort the live transport (if any) with `err` and stop any dial or reconnect loop.
	fn teardown(&self, err: moq_net::Error) {
		match &self.inner {
			Inner::Connection(connection, _) => connection.abort(err),
			Inner::Session(session) => session.abort(err),
		}
	}
}

impl Drop for MoqSession {
	fn drop(&mut self) {
		let _guard = crate::ffi::enter();
		// Close the transport while the runtime is entered. The backend spawns a
		// lingering CLOSE task, which panics if no reactor is in context. We can't leave this to the last `Session` clone's drop: clones
		// live in the `closed` task and the connection state, released after
		// this guard, off-runtime. Close-once dedup then makes those trailing drops no-ops.
		if matches!(self.ending.get_mut().recover(), Ending::Open) {
			self.teardown(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		}
	}
}

#[uniffi::export]
impl MoqSession {
	/// The negotiated transport, or `None` while disconnected or after the session closes.
	/// A client may use a different transport after reconnecting.
	pub fn transport(&self) -> Option<MoqTransport> {
		match &self.inner {
			Inner::Connection(connection, _) => connection.live().map(|live| live.transport.into()),
			Inner::Session(session) => session
				.poll_closed(&kio::Waiter::noop())
				.is_pending()
				.then_some(session.transport),
		}
	}

	/// Wait until the session is over.
	///
	/// A client session resolves when its connection stops for good: `Err` with the
	/// terminal error when it gave up (retries exhausted, or the session's close reason
	/// with reconnecting disabled), `Ok` after a local [`shutdown`](Self::shutdown) /
	/// [`cancel`](Self::cancel), or the drain error if shutdown failed. A shutdown requested after
	/// `cancel` reports the cancel's error. Transient drops the reconnect loop rides out do not
	/// resolve this; watch [`state_changed`](Self::state_changed) for those. A server-accepted
	/// session reports a requested drain's result, otherwise the session's close reason.
	pub async fn closed(&self) -> Result<(), MoqError> {
		let terminal = self
			.watch(self.closed.run(|inner| async move {
				match &*inner {
					Inner::Connection(connection, _) => connection.closed().await.map_err(map_closed_error),
					Inner::Session(session) => session.closed().await,
				}
			}))
			.await;
		// The client loop can stop as soon as the drain starts. Serialize this read
		// with publication so an existing waiter cannot miss the drain's result.
		let shutdown = match &*self.ending.lock().checked()? {
			Ending::Open | Ending::Cancelled { drain: false, .. } => return terminal,
			// A driver panic still outranks the cancel, as it would a drain's result.
			Ending::Cancelled { err, drain: true } => {
				return self
					.publisher
					.inner()
					.driver
					.check()
					.and(self.consumer.driver.check())
					.and(Err(err.clone()));
			}
			Ending::Draining { shutdown, .. } => shutdown.clone(),
		};
		shutdown.finished().await
	}

	/// Read the connection lifecycle fields together without advancing any watcher.
	pub fn state(&self) -> MoqConnectionState {
		let _runtime = crate::ffi::enter();
		match &self.inner {
			Inner::Connection(_, lifecycle) => lifecycle.lock().recover().state(),
			Inner::Session(session) => session.state(),
		}
	}

	/// Wait for a revision different from `after`, without sharing a cursor with other callers.
	///
	/// Pass the revision from this session's last snapshot. Changes between reading and
	/// waiting are returned immediately; repeated failed dials advance it too. The final
	/// snapshot reports `Closed`; waiting again at that revision returns the close reason.
	pub async fn state_changed(&self, after: u64) -> Result<MoqConnectionState, MoqError> {
		self.watch(Task::new(self.inner.clone()).run(|inner| async move {
			match &*inner {
				Inner::Connection(_, lifecycle) => {
					kio::wait(|waiter| lifecycle.lock().recover().poll_changed(waiter, after)).await
				}
				Inner::Session(session) => {
					let state = session.state();
					if state.revision != after {
						return Ok(state);
					}
					if let MoqConnectionPhase::Closed { failure } = state.phase {
						return Err(failure.unwrap_or(MoqError::Closed));
					}
					let _ = session.closed::<()>().await;
					Ok(session.state())
				}
			}
		}))
		.await
	}

	/// Close the session with the given error code, stopping any reconnect loop. Only the first
	/// cancel takes effect: a later one, whatever its code, does nothing.
	pub fn cancel(&self, code: u32) {
		let _guard = crate::ffi::enter();
		// Code 0 is a clean close, which the session itself reports as `Session(Cancel)`: `Closed`.
		let err: moq_net::Error = moq_net::SessionError::from_code(code).into();
		let mut ending = self.ending.lock().recover();
		match &mut *ending {
			Ending::Open => {
				*ending = Ending::Cancelled {
					err: err.clone().into(),
					drain: false,
				}
			}
			// The first cancel's code is the one the peer sees, so a later one sends nothing.
			Ending::Cancelled { .. } | Ending::Draining { cancelled: true, .. } => return,
			// A cancel still interrupts a drain.
			Ending::Draining { cancelled, .. } => *cancelled = true,
		}
		drop(ending);
		self.teardown(err);
		// NOTE: we don't abort the closed Task; the teardown above resolves it
		// (with the close reason, or Ok once the connection loop stops).
	}

	/// Request a draining close now; wait for its result with [`closed`](Self::closed).
	///
	/// Finish or close live tracks first. The request survives disposal of this
	/// handle or a `closed()` waiter; repeated requests share the same drain.
	/// `cancel` stays immediate; after it, this drains nothing and `closed()` reports the
	/// cancel. The name avoids Kotlin's generated `AutoCloseable.close()`, which releases
	/// the handle.
	/// `moq-lite-05` and newer wait for the peer to receive the tail; older Lite
	/// versions and IETF wait only for transport ACKs.
	/// A drain that takes longer than one second ends with a delivery timeout.
	pub fn shutdown(&self) {
		let _guard = crate::ffi::enter();
		let mut ending = self.ending.lock().recover();
		match &mut *ending {
			Ending::Open => {}
			Ending::Cancelled { drain, .. } => {
				*drain = true;
				return;
			}
			Ending::Draining { .. } => return,
		}
		let result = kio::Producer::new(None);
		let receiver = result.consume();
		let inner = self.inner.clone();
		// Keep the origins, not just the connection, alive through the drain.
		let publisher = self.publisher.clone();
		let consumer = self.consumer.clone();
		let task = crate::ffi::spawn(async move {
			let completed = match inner {
				Inner::Connection(connection, _) => connection.close().await.map_err(map_closed_error),
				Inner::Session(session) => session.close().await,
			};
			let completed = publisher
				.inner()
				.driver
				.check()
				.and(consumer.driver.check())
				.and(completed);
			*result
				.write()
				.unwrap_or_else(|_| unreachable!("the drain owns its completion")) = Some(completed);
		});
		*ending = Ending::Draining {
			shutdown: Shutdown { result: receiver, task },
			cancelled: false,
		};
	}

	/// The publish-side origin: where local broadcasts get advertised
	/// to the remote. Either the producer the caller wired via
	/// client config or request accept arguments, or one
	/// auto-created if neither was set.
	pub fn publish(&self) -> Arc<MoqOriginProducer> {
		self.publisher.clone()
	}

	/// The subscribe-side origin: a read handle for receiving
	/// announcements pushed by the remote. Either derived from the
	/// consume origin the caller supplied, or auto-created if
	/// neither was set.
	pub fn consume(&self) -> Arc<MoqOriginConsumer> {
		self.consumer.clone()
	}

	/// Consume a named broadcast directly over this session without waiting for prior
	/// announcements or discovery.
	///
	/// Track subscriptions, fetches, datagrams, and track listings opened on the returned
	/// consumer go directly to the peer even when the peer sent no `PUBLISH_NAMESPACE` or
	/// `ANNOUNCE` and refuses `SUBSCRIBE_NAMESPACE`.
	///
	/// The consumer resolves only renditions in this broadcast. Consume sibling broadcasts
	/// separately. The consumer ends with the current session, so call again after reconnecting.
	///
	/// Fails with `Closed` while a reconnecting client session has no live connection, and
	/// with the recorded close error (such as `Protocol`) once an accepted session has ended.
	pub fn consume_broadcast(&self, path: String) -> Result<Arc<MoqBroadcastConsumer>, MoqError> {
		let _guard = crate::ffi::enter();
		let broadcast = match &self.inner {
			Inner::Connection(connection, _) => connection
				.live()
				.ok_or(moq_net::Error::Closed)?
				.consume_broadcast(path)?,
			Inner::Session(session) => session.consume_broadcast(path)?,
		};
		Ok(Arc::new(MoqBroadcastConsumer::standalone(
			broadcast,
			self.consumer.driver.clone(),
		)))
	}

	/// The session's bandwidth allocator, used to divide the connection's send
	/// estimate among tracks sharing it.
	///
	/// Every call returns a handle to the same registry, so reservations made
	/// through one are visible to the others. A client handle survives
	/// reconnects: the grant is `None` while disconnected and resumes on the
	/// next connection. An accepted session with no congestion estimate mints
	/// an unlimited allocator, which reports `None` for every reservation.
	pub fn allocator(&self) -> Arc<MoqAllocator> {
		self.allocator.clone()
	}

	/// The session's viewers, used to divide the connection's receive estimate among
	/// the broadcasts watched over it.
	///
	/// Every call returns a handle to the same registry, and the session sends what its
	/// viewers add up to as its PROBE target. A client handle survives reconnects: a
	/// viewer reads `None` while disconnected and resumes on the next connection.
	pub fn viewers(&self) -> Arc<crate::bandwidth::MoqViewers> {
		Arc::new(crate::bandwidth::MoqViewers::new(match &self.inner {
			Inner::Connection(connection, _) => connection.viewers(),
			Inner::Session(session) => session.viewers(),
		}))
	}

	/// Follow the grant the peer gave this session.
	///
	/// Every call returns an independent consumer. A client session's grant follows each
	/// reconnect, reading `None` while offline.
	pub fn grants(&self) -> Arc<MoqGrantConsumer> {
		Arc::new(MoqGrantConsumer::new(&match &self.inner {
			Inner::Connection(connection, _) => connection.auth(),
			Inner::Session(session) => session.auth(),
		}))
	}

	/// Present a request token on this session, for a route or claim to carry with
	/// `set_auth`.
	///
	/// On moq-transport it rides each naming route's announcing request as its
	/// `AUTHORIZATION TOKEN`; on moq-lite it needs AUTH, where it earns a grant on the
	/// session. A client session presents it again on every reconnect, and with no session
	/// live it waits for the next one. Learn the peer's verdict with
	/// [`MoqCredential::answered`].
	///
	/// Errors with `Config` for an empty token, and with the session's end once it closed.
	pub fn credential(&self, token: String) -> Result<Arc<MoqCredential>, MoqError> {
		let _guard = crate::ffi::enter();
		if token.is_empty() {
			return Err(MoqError::Config {
				reason: "a token cannot be empty".into(),
			});
		}
		let auth = match &self.inner {
			Inner::Connection(connection, _) => connection.auth(),
			Inner::Session(session) => session.auth(),
		};
		Ok(Arc::new(MoqCredential::new(auth.add(token)?)))
	}

	/// The credentials a client session presents, to replace while it runs.
	///
	/// `None` for a server-accepted session, which presents none.
	pub fn tokens(&self) -> Option<Arc<MoqTokens>> {
		match &self.inner {
			Inner::Connection(connection, _) => Some(Arc::new(MoqTokens {
				inner: connection.tokens(),
			})),
			Inner::Session(_) => None,
		}
	}

	/// Hold receive-estimate demand until the returned consumer is released.
	pub fn recv_bandwidth(&self) -> Option<Arc<crate::bandwidth::MoqBandwidthConsumer>> {
		let consumer = match &self.inner {
			Inner::Connection(connection, _) => Some(connection.recv_bandwidth()),
			Inner::Session(session) => session.recv_bandwidth(),
		}?;
		Some(Arc::new(crate::bandwidth::MoqBandwidthConsumer::new(consumer)))
	}

	/// Snapshot the current connection statistics (RTT, bandwidth estimates,
	/// byte/packet counters). Cheap to call; intended for periodic polling.
	///
	/// Individual fields are `None` when the transport backend doesn't report
	/// them, or (on a client session) while the connection is between sessions;
	/// see [`MoqConnectionStats`].
	/// Reading statistics does not request receive estimates.
	pub fn stats(&self) -> MoqConnectionStats {
		let _guard = crate::ffi::enter();
		match &self.inner {
			Inner::Connection(connection, _) => match connection.monitor().snapshot() {
				Some(snapshot) => MoqConnectionStats::new(snapshot.stats, Some(snapshot.version)),
				None => MoqConnectionStats::new(Default::default(), None),
			},
			Inner::Session(session) => MoqConnectionStats::new(session.stats(), Some(session.version())),
		}
	}
}
