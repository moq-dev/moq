//! QUIC transport tuning.
//!
//! One [`Config`] (`--quic-*`) carries the per-connection knobs (stream limits,
//! GSO, timeouts) that each backend applies. They mean the same thing whichever
//! way a connection was opened, so it is spelled once and shared by
//! the MoQ `connect` and `listen` helpers rather than owned by either.
//!
//! The knobs that only apply when accepting (the QUIC preferred address and the
//! QUIC-LB connection-ID encoding) live on `listen::Config` instead.
//! Not every backend honors every knob, see the field docs.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::cli::Duration as CliDuration;

mod backend;
pub(crate) use backend::PreHandshakePermit;
pub(crate) use backend::{Client, Closer, Options, Server, accept};
pub use backend::{Dialer, Error};
pub mod demux;

/// Live counters for one QUIC endpoint, shared by all its connections.
#[derive(Clone, Debug)]
pub struct Metrics {
	tx_oversized: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Metrics {
	pub(crate) fn new() -> Self {
		Self {
			tx_oversized: Default::default(),
		}
	}

	/// Data datagrams rejected as oversized, counting each GSO segment and excluding MTU probes.
	pub fn tx_oversized(&self) -> u64 {
		self.tx_oversized.load(std::sync::atomic::Ordering::Relaxed)
	}
}

#[cfg(feature = "_test")]
pub mod driver;
#[cfg(not(feature = "_test"))]
#[expect(
	dead_code,
	unused_imports,
	reason = "parts serve only the tests the `_test` feature publishes it for"
)]
pub(crate) mod driver;

#[cfg(feature = "_test")]
pub mod web;
#[cfg(not(feature = "_test"))]
#[expect(
	dead_code,
	unused_imports,
	reason = "parts serve only the tests the `_test` feature publishes it for"
)]
pub(crate) mod web;

pub use kuic::{CidGenerator, ConnectionId, RandomConnectionIdGenerator};
pub use kuic_sock::shard::Shard;

/// Builds the connection ID generator each QUIC endpoint of a listener issues its IDs from
/// (`listen::Config::cids`).
///
/// Called once per endpoint with its worker index (0 for a single-socket listener) and, for a
/// member of a reuseport group this process bound or adopted, the [`Shard`] its IDs must name for
/// the group's steering filter to deliver their packets back to it. To observe every issued ID
/// without encoding the shard twice, wrap a [`RandomConnectionIdGenerator`] configured with
/// [`set_shard(shard.index(), shard.count(), shard.handoff())`](RandomConnectionIdGenerator::set_shard).
/// Delegate [`CidGenerator::validate`] too, so a live neighbor's IDs never draw a reset.
#[derive(Clone)]
pub struct Cids {
	build: Arc<dyn Fn(u16, Option<Shard>) -> Arc<dyn CidGenerator> + Send + Sync>,
	shared: bool,
}

/// A custom generator cannot be shared by a reuseport group unless it encodes each endpoint's
/// shard. Use [`Cids::new`] for a callback that receives the shard, or use the conversion only
/// for a single-socket listener.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CidsError {
	/// A shared generator was used where each reuseport worker needs a shard-specific generator.
	#[error("a shared connection ID generator cannot serve a sharded listener")]
	SharedWithShard,
}

impl Cids {
	/// Call `build` for each endpoint's generator.
	pub fn new(build: impl Fn(u16, Option<Shard>) -> Arc<dyn CidGenerator> + Send + Sync + 'static) -> Self {
		Self {
			build: Arc::new(build),
			shared: false,
		}
	}

	/// The generator for worker `worker`, a member of `shard` when the group is steered by shard.
	pub fn build(&self, worker: u16, shard: Option<Shard>) -> Result<Arc<dyn CidGenerator>, CidsError> {
		if self.shared && shard.as_ref().is_some_and(|shard| shard.count() > 1) {
			return Err(CidsError::SharedWithShard);
		}
		Ok((self.build)(worker, shard))
	}

	/// Whether every endpoint gets the same generator.
	#[cfg(target_os = "linux")]
	pub(crate) fn shared(&self) -> bool {
		self.shared
	}
}

/// Every endpoint shares the one generator. This is valid for a single socket, where no shard
/// encoding is needed. Sharded listeners reject it when they build their workers.
impl From<Arc<dyn CidGenerator>> for Cids {
	fn from(generator: Arc<dyn CidGenerator>) -> Self {
		Self {
			build: Arc::new(move |_, _| generator.clone()),
			shared: true,
		}
	}
}

impl PartialEq for Cids {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.build, &other.build) && self.shared == other.shared
	}
}

impl std::fmt::Debug for Cids {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Cids")
	}
}

/// The routable server ID a QUIC-LB load balancer encodes into connection IDs.
///
/// Parsed from, and serialized as, a hex string. Its length must match the load
/// balancer's configured server-ID length.
#[serde_with::serde_as]
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ServerId(#[serde_as(as = "serde_with::hex::Hex")] pub(crate) Vec<u8>);

impl ServerId {
	pub(crate) fn len(&self) -> usize {
		self.0.len()
	}
}

impl std::fmt::Debug for ServerId {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("ServerId").field(&hex::encode(&self.0)).finish()
	}
}

impl std::str::FromStr for ServerId {
	type Err = hex::FromHexError;

	fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
		hex::decode(s).map(Self)
	}
}

/// Resolved QUIC-LB connection-ID encoding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LoadBalancer {
	/// The routable server identifier encoded into each connection ID.
	pub id: ServerId,
	/// Number of random nonce bytes appended to each connection ID.
	pub nonce: usize,
	/// Forwarding to the other servers behind this one's address.
	pub forward: Option<Forward>,
}

/// Resolved QUIC-LB forwarding, every setting present.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Forward {
	/// The forward socket's address.
	pub bind: std::net::SocketAddr,
	/// The shared key file.
	pub key: PathBuf,
	/// The peer map file.
	pub peers: PathBuf,
}

/// The congestion control algorithm for a QUIC connection.
///
/// A new algorithm moq-tokio ships joins as a variant named after it. An application's own
/// controller runs through [`CongestionControl::Custom`].
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum CongestionControl {
	/// KBR, the default: [`Self::Bbr`] that also steps down when a lossless capacity drop builds
	/// a queue, read from the round trip time. It typically reacts within 1 s when a bulk flow's
	/// capacity falls to a quarter, but can take about 11 s when it falls to a tenth
	/// (<https://github.com/moq-dev/moq/issues/13929>).
	#[default]
	Kbr,
	/// BBR v3: tracks the measured delivery rate and RTT instead of waiting for loss, which
	/// keeps queues short and the send rate steady enough for an encoder to track.
	Bbr,
	/// CUBIC: grows until it drops packets, so the send rate sawtooths.
	/// Throughput-oriented, and the default on most stacks.
	Cubic,
	/// No congestion control and no pacing, for tests and controlled links.
	Unlimited,
	/// An application's own controller, which the transport builds through its
	/// [`kongest::Factory`] whenever it needs a fresh one.
	///
	/// Rust only: it has no CLI, TOML, or environment spelling, and serializing a config
	/// holding it fails. Two values are equal, and hash alike, only when they hold the same
	/// `Arc`.
	///
	/// The controller gets the built-in ones' per-packet inputs, with two limits: moq-tokio
	/// never enables peer receive timestamps, so [`kongest::Acked::received`] is always `None`,
	/// and kongest's probe hook (`Controller::probe_clusters`) stays behind its `lab`
	/// feature, so the controller can't size native bandwidth probes.
	#[serde(skip)]
	Custom(std::sync::Arc<dyn kongest::Factory + Send + Sync>),
}

impl CongestionControl {
	/// An application's own controller, which `build` makes for each path from what the path
	/// starts with: a [`Self::Custom`] needing no [`kongest::Factory`] of its own.
	///
	/// The transport calls `build` whenever it needs a fresh controller, as for a new path or one
	/// that migrated to another address, so state `build` captures is shared by every controller
	/// of the connections that run it.
	pub fn custom(build: impl Fn(kongest::Init) -> Box<dyn kongest::Controller> + Send + Sync + 'static) -> Self {
		Self::Custom(std::sync::Arc::new(Build(build)))
	}

	/// The algorithm names a text form accepts, with each one's CLI help.
	const NAMED: [(&'static str, Self, &'static str); 4] = [
		(
			"kbr",
			Self::Kbr,
			"KBR, the default: BBR v3 that also steps down when a lossless capacity drop builds a queue, read from the round trip time.",
		),
		(
			"bbr",
			Self::Bbr,
			"BBR v3: tracks the measured delivery rate and RTT instead of waiting for loss, which keeps queues short and the send rate steady enough for an encoder to track.",
		),
		(
			"cubic",
			Self::Cubic,
			"CUBIC: grows until it drops packets, so the send rate sawtooths. Throughput-oriented, and the default on most stacks.",
		),
		(
			"unlimited",
			Self::Unlimited,
			"No congestion control and no pacing, for tests and controlled links.",
		),
	];
}

/// The [`kongest::Factory`] behind [`CongestionControl::custom`].
struct Build<F>(F);

impl<F: Fn(kongest::Init) -> Box<dyn kongest::Controller>> kongest::Factory for Build<F> {
	fn build(self: std::sync::Arc<Self>, init: kongest::Init) -> Box<dyn kongest::Controller> {
		(self.0)(init)
	}
}

/// Written by hand because [`CongestionControl::Custom`] has no text form, which the derive
/// can't express: only the named algorithms are words.
impl usage_rs::argv::spec::ValueEnum for CongestionControl {
	const CHOICES: &'static [&'static str] = &[Self::NAMED[0].0, Self::NAMED[1].0, Self::NAMED[2].0, Self::NAMED[3].0];
	const DETAILS: &'static [usage_rs::argv::spec::ChoiceMeta<'static>] = &[
		usage_rs::argv::spec::ChoiceMeta {
			value: Self::NAMED[0].0,
			help: Some(Self::NAMED[0].2),
			hide: false,
			aliases: &[],
		},
		usage_rs::argv::spec::ChoiceMeta {
			value: Self::NAMED[1].0,
			help: Some(Self::NAMED[1].2),
			hide: false,
			aliases: &[],
		},
		usage_rs::argv::spec::ChoiceMeta {
			value: Self::NAMED[2].0,
			help: Some(Self::NAMED[2].2),
			hide: false,
			aliases: &[],
		},
		usage_rs::argv::spec::ChoiceMeta {
			value: Self::NAMED[3].0,
			help: Some(Self::NAMED[3].2),
			hide: false,
			aliases: &[],
		},
	];
	const IGNORE_CASE: bool = true;

	fn from_choice(value: &str) -> Option<Self> {
		Self::NAMED
			.into_iter()
			.find_map(|(name, algorithm, _)| name.eq_ignore_ascii_case(value).then_some(algorithm))
	}
}

/// Parses the same spellings the CLI and TOML accept (`kbr`, `bbr`, `cubic`, `unlimited`), case-insensitively.
impl std::str::FromStr for CongestionControl {
	type Err = String;

	fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
		<Self as usage_rs::argv::spec::ValueEnum>::from_choice(s)
			.ok_or_else(|| format!("unknown congestion control: {s} (expected kbr, bbr, cubic, or unlimited)"))
	}
}

impl std::fmt::Debug for CongestionControl {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Kbr => f.write_str("Kbr"),
			Self::Bbr => f.write_str("Bbr"),
			Self::Cubic => f.write_str("Cubic"),
			Self::Unlimited => f.write_str("Unlimited"),
			// The pointer is what equality compares.
			Self::Custom(factory) => f.debug_tuple("Custom").field(&std::sync::Arc::as_ptr(factory)).finish(),
		}
	}
}

/// Compares [`CongestionControl::Custom`] by its `Arc`'s pointer, since a factory has no value
/// to compare.
impl PartialEq for CongestionControl {
	fn eq(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Custom(a), Self::Custom(b)) => std::sync::Arc::ptr_eq(a, b),
			_ => std::mem::discriminant(self) == std::mem::discriminant(other),
		}
	}
}

impl Eq for CongestionControl {}

/// Hashes [`CongestionControl::Custom`] by its `Arc`'s pointer, agreeing with [`PartialEq`].
impl std::hash::Hash for CongestionControl {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		std::mem::discriminant(self).hash(state);
		if let Self::Custom(factory) = self {
			// The data address only, as `Arc::ptr_eq` compares.
			std::sync::Arc::as_ptr(factory).cast::<()>().hash(state);
		}
	}
}

/// The controller factory a QUIC transport config holds, so every runtime builds the same one.
impl From<CongestionControl> for std::sync::Arc<dyn kongest::Factory + Send + Sync> {
	fn from(algorithm: CongestionControl) -> Self {
		match algorithm {
			CongestionControl::Kbr => std::sync::Arc::new(kongest::bbr3::Config::kbr()),
			CongestionControl::Bbr => std::sync::Arc::new(kongest::bbr3::Config::default()),
			CongestionControl::Cubic => std::sync::Arc::new(kongest::cubic::Config::default()),
			CongestionControl::Unlimited => std::sync::Arc::new(kongest::Unlimited),
			CongestionControl::Custom(factory) => factory,
		}
	}
}

/// Default maximum number of concurrent QUIC streams (bidi and uni) per connection.
pub const DEFAULT_MAX_STREAMS: u64 = 10_000;

/// Default connection-wide receive window, used when [`Config::receive_window`] is unset.
///
/// Bounds how much unread data and incomplete messages one peer can make us buffer across
/// all of its streams. It has to be at least moq-net's
/// `transport::MIN_RECEIVE_WINDOW`, one 1 MiB segment. 4 MiB sustains about 270 Mbps at a
/// 100 ms RTT, room for any one viewer or publisher, and lets a session pause any number of
/// group streams for slow readers: half the window is split among them, the first taking the
/// most.
pub const DEFAULT_RECEIVE_WINDOW: u64 = 4 << 20;
const _: () = assert!(DEFAULT_RECEIVE_WINDOW >= moq_net::transport::MIN_RECEIVE_WINDOW);

/// Default per-stream receive window, used when [`Config::stream_receive_window`] is unset.
///
/// Stream credit returns as bytes are read, whether or not their message is complete,
/// so this only paces one stream: enough for a single group stream to reach about
/// 270 Mbps at a 100 ms RTT, the same as the default connection window. A stream paced for a
/// slow reader holds less: its credit shrinks to the room its group has left. The connection
/// window, not this, bounds what all of a peer's streams hold together.
pub const DEFAULT_STREAM_RECEIVE_WINDOW: u64 = 4 << 20;

/// Default cap on outgoing data held until acknowledged, used when [`Config::send_window`] is unset.
///
/// Matches [`DEFAULT_RECEIVE_WINDOW`], the most a peer with the defaults takes in flight, so
/// a slow peer's connection buffers no more than it could receive.
pub const DEFAULT_SEND_WINDOW: u64 = 4 << 20;

/// Default idle timeout before an inactive connection is dropped.
///
/// A peer that dies or drops off the network sends no close, so this is how long
/// its routes and subscriptions stay stuck. Short enough to fail over in seconds;
/// the PING interval, derived from it, keeps a live but quiet peer from reaching it.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default idle timeout of a QMux session (WebSocket, TCP, TLS, Unix) when `quic.idle_timeout`
/// is unset.
///
/// Longer than QUIC's: QUIC probes an unheard peer every PING interval past its congestion
/// window, but a QMux probe waits behind TCP, whose retransmits back off exponentially, so after
/// an outage the peer may not hear the next one until about twice the outage has passed. 30s
/// keeps a session through the outages QUIC's 10s survives.
pub const DEFAULT_QMUX_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The `--quic-*` transport section, applied to dialed and accepted connections alike.
#[derive(Clone, PartialEq, Debug, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Maximum number of concurrent QUIC streams each side may open, per direction.
	/// Defaults to 10,000; zero is refused. Lowering it to limit the peer also limits the
	/// streams this side opens, unless `max_local_streams` is set. MoQ opens a stream per
	/// group, so busy endpoints want this high.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-max-streams",
		long = "quic-max-streams",
		env = "MOQ_QUIC_MAX_STREAMS",
		setting = "quic.max_streams"
	)]
	pub max_streams: Option<u64>,

	/// Maximum number of concurrent QUIC streams this side may open, per direction, within what
	/// the peer allows. Defaults to `max_streams`; zero is refused.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-max-local-streams",
		long = "quic-max-local-streams",
		env = "MOQ_QUIC_MAX_LOCAL_STREAMS",
		setting = "quic.max_local_streams"
	)]
	pub max_local_streams: Option<std::num::NonZeroU64>,

	/// Enable UDP generic segmentation offload (GSO).
	///
	/// GSO batches sends into one syscall for throughput, but some NICs and
	/// middleboxes mangle segmented packets. Defaults to on.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-gso",
		long = "quic-gso",
		env = "MOQ_QUIC_GSO",
		setting = "quic.gso",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	pub gso: Option<bool>,

	/// Idle timeout before an inactive connection is dropped. Defaults to 10s for QUIC and
	/// 30s for QMux (WebSocket, TCP, TLS, Unix), whose probes wait behind TCP's retransmit
	/// backoff; set, it applies to both. `none` turns it off, and zero is refused. With it off on
	/// both ends and no `ping_interval`, a quiet QMux session sends nothing, so a proxy with its own idle limit
	/// (Cloudflare's is about 100s) may close it; QUIC keeps probing.
	///
	/// Both ends use the smaller of their timeouts, so either side can shorten it.
	#[usage(
		name = "quic-idle-timeout",
		long = "quic-idle-timeout",
		env = "MOQ_QUIC_IDLE_TIMEOUT",
		setting = "quic.idle_timeout"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub idle_timeout: Option<crate::cli::Bound>,

	/// How long the peer may go unheard before a PING probes it. Defaults to 3/10 of the
	/// effective idle timeout: the one both ends settle on, but never less than three probe
	/// timeouts on QUIC or a second on QMux (3s against the 10s default), so changing the idle
	/// timeout needs no matching change here. The peer counts as stale once unheard for
	/// twice the interval, or on QUIC once it leaves sends unacknowledged that long, of which
	/// even an idle or receive-only session makes one per interval. A peer's shorter idle timeout
	/// speeds up probing but not staleness, which follows our own settings.
	///
	/// Set it for a NAT binding that lives shorter than the idle timeout, or to learn sooner
	/// that a peer went quiet. A value at or above half the idle timeout leaves no stale window
	/// before the idle timeout closes the session, and one under the path's round trip reports
	/// the peer stale before each probe's answer can arrive. A value no shorter than the
	/// effective idle timeout could never keep the connection up, so the derived interval runs
	/// instead. Zero is refused.
	#[usage(
		name = "quic-ping-interval",
		long = "quic-ping-interval",
		env = "MOQ_QUIC_PING_INTERVAL",
		setting = "quic.ping_interval"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ping_interval: Option<crate::cli::Duration>,

	/// The released `keep_alive` key, parsed only so [`Config::deprecated`] can name
	/// [`ping_interval`](Self::ping_interval), which replaced it.
	#[usage(skip)]
	#[serde(default, skip_serializing)]
	pub(crate) keep_alive: Option<crate::cli::Duration>,

	/// Enable path MTU discovery, which falls back to 1200-byte packets on a path that drops
	/// larger ones. Defaults to on.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-mtu-discovery",
		long = "quic-mtu-discovery",
		env = "MOQ_QUIC_MTU_DISCOVERY",
		setting = "quic.mtu_discovery",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	pub mtu_discovery: Option<bool>,

	/// Congestion control algorithm: `kbr` (BBR v3 with an RTT step-down, the default), `bbr`,
	/// `cubic`, or `unlimited`.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-congestion-control",
		long = "quic-congestion-control",
		env = "MOQ_QUIC_CONGESTION_CONTROL",
		value_enum,
		setting = "quic.congestion_control"
	)]
	pub congestion_control: Option<CongestionControl>,

	/// Connection-wide receive window, in bytes: how much data the peer may have
	/// in flight or in incomplete messages across every stream at once. Defaults to
	/// 4 MiB, and must fit the largest unit a session assembles, one 1 MiB segment.
	///
	/// When incomplete messages fill it, the least urgent stream is cancelled.
	///
	/// Raise it when a fat, long path is idling below the link rate: the window
	/// has to cover the bandwidth-delay product or the peer stalls waiting for
	/// credit.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-receive-window",
		long = "quic-receive-window",
		env = "MOQ_QUIC_RECEIVE_WINDOW",
		setting = "quic.receive_window"
	)]
	pub receive_window: Option<u64>,

	/// Per-stream receive window, in bytes. Defaults to 4 MiB.
	///
	/// Stream credit returns as bytes are read, whether or not their message is
	/// complete, so a smaller window only adds round trips to a large frame. The
	/// connection window bounds what incomplete messages hold.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-stream-receive-window",
		long = "quic-stream-receive-window",
		env = "MOQ_QUIC_STREAM_RECEIVE_WINDOW",
		setting = "quic.stream_receive_window"
	)]
	pub stream_receive_window: Option<u64>,

	/// Cap on outgoing data held until acknowledged, in bytes, regardless of what the peer
	/// allows. Defaults to 4 MiB.
	///
	/// This bounds the transport send buffer.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-send-window",
		long = "quic-send-window",
		env = "MOQ_QUIC_SEND_WINDOW",
		setting = "quic.send_window"
	)]
	pub send_window: Option<u64>,

	/// Write qlog traces into this directory, which must already exist.
	///
	/// Each endpoint writes one file, shared by its connections.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[usage(name = "quic-qlog", long = "quic-qlog", env = "MOQ_QUIC_QLOG", setting = "quic.qlog")]
	#[usage(value_hint = usage_rs::ValueHint::DirPath)]
	pub qlog: Option<PathBuf>,

	/// Danger: append TLS session secrets to this private file, for debugging.
	///
	/// Anyone holding this file can decrypt captured traffic. The native QUIC backend
	/// opens it at initialization.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "quic-keylog",
		long = "quic-keylog",
		env = "MOQ_QUIC_KEYLOG",
		setting = "quic.keylog"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	pub keylog: Option<PathBuf>,

	/// The old role-prefixed spellings, kept parsing but hidden. Never read as
	/// settings: [`Config::deprecated`] names what replaced each one so a process
	/// can say so and stop. Not a TOML surface (config files use the canonical
	/// names).
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,
}

/// The hidden `--client-quic-*` / `--server-quic-*` spellings (and their env
/// vars), from when the endpoint config was split by role.
#[derive(Clone, PartialEq, Debug, Default, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(
		name = "client-quic-max-streams",
		long = "client-quic-max-streams",
		alias = "client-max-streams",
		env = "MOQ_CLIENT_QUIC_MAX_STREAMS",
		hide = true
	)]
	client_max_streams: Option<u64>,

	#[usage(
		name = "server-quic-max-streams",
		long = "server-quic-max-streams",
		alias = "server-max-streams",
		env = "MOQ_SERVER_QUIC_MAX_STREAMS",
		hide = true
	)]
	server_max_streams: Option<u64>,

	#[usage(
		name = "client-quic-gso",
		long = "client-quic-gso",
		env = "MOQ_CLIENT_QUIC_GSO",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
		hide = true,
	)]
	client_gso: Option<bool>,

	#[usage(
		name = "server-quic-gso",
		long = "server-quic-gso",
		env = "MOQ_SERVER_QUIC_GSO",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
		hide = true,
	)]
	server_gso: Option<bool>,

	#[usage(
		name = "client-quic-idle-timeout",
		long = "client-quic-idle-timeout",
		env = "MOQ_CLIENT_QUIC_IDLE_TIMEOUT",
		hide = true
	)]
	client_idle_timeout: Option<CliDuration>,

	#[usage(
		name = "server-quic-idle-timeout",
		long = "server-quic-idle-timeout",
		env = "MOQ_SERVER_QUIC_IDLE_TIMEOUT",
		hide = true
	)]
	server_idle_timeout: Option<CliDuration>,

	#[usage(
		name = "quic-keep-alive",
		long = "quic-keep-alive",
		env = "MOQ_QUIC_KEEP_ALIVE",
		hide = true
	)]
	keep_alive: Option<CliDuration>,

	#[usage(
		name = "client-quic-keep-alive",
		long = "client-quic-keep-alive",
		env = "MOQ_CLIENT_QUIC_KEEP_ALIVE",
		hide = true
	)]
	client_keep_alive: Option<CliDuration>,

	#[usage(
		name = "server-quic-keep-alive",
		long = "server-quic-keep-alive",
		env = "MOQ_SERVER_QUIC_KEEP_ALIVE",
		hide = true
	)]
	server_keep_alive: Option<CliDuration>,

	#[usage(
		name = "client-quic-mtu-discovery",
		long = "client-quic-mtu-discovery",
		env = "MOQ_CLIENT_QUIC_MTU_DISCOVERY",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
		hide = true,
	)]
	client_mtu_discovery: Option<bool>,

	#[usage(
		name = "server-quic-mtu-discovery",
		long = "server-quic-mtu-discovery",
		env = "MOQ_SERVER_QUIC_MTU_DISCOVERY",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
		hide = true,
	)]
	server_mtu_discovery: Option<bool>,

	#[usage(
		name = "client-quic-congestion-control",
		long = "client-quic-congestion-control",
		env = "MOQ_CLIENT_QUIC_CONGESTION_CONTROL",
		hide = true
	)]
	client_congestion_control: Option<String>,

	#[usage(
		name = "server-quic-congestion-control",
		long = "server-quic-congestion-control",
		env = "MOQ_SERVER_QUIC_CONGESTION_CONTROL",
		hide = true
	)]
	server_congestion_control: Option<String>,

	#[usage(
		name = "client-quic-qlog",
		long = "client-quic-qlog",
		env = "MOQ_CLIENT_QUIC_QLOG",
		hide = true
	)]
	client_qlog: Option<PathBuf>,

	#[usage(
		name = "server-quic-qlog",
		long = "server-quic-qlog",
		env = "MOQ_SERVER_QUIC_QLOG",
		hide = true
	)]
	server_qlog: Option<PathBuf>,
}

impl Legacy {
	/// The released spellings in use, each paired with what replaced it.
	///
	/// The note is the same on every line and is the point of the message: these
	/// knobs used to bound one direction, so a deployment moving to the shared
	/// section is also widening what the value applies to.
	fn deprecated(&self) -> crate::cli::Deprecated {
		const SHARED: &str = "now applies to dialed and accepted connections alike";

		let mut found = crate::cli::Deprecated::default();
		for (used, old, env) in [
			(
				self.client_max_streams.is_some(),
				"--client-quic-max-streams",
				"MOQ_CLIENT_QUIC_MAX_STREAMS",
			),
			(
				self.server_max_streams.is_some(),
				"--server-quic-max-streams",
				"MOQ_SERVER_QUIC_MAX_STREAMS",
			),
			(self.client_gso.is_some(), "--client-quic-gso", "MOQ_CLIENT_QUIC_GSO"),
			(self.server_gso.is_some(), "--server-quic-gso", "MOQ_SERVER_QUIC_GSO"),
			(
				self.client_idle_timeout.is_some(),
				"--client-quic-idle-timeout",
				"MOQ_CLIENT_QUIC_IDLE_TIMEOUT",
			),
			(
				self.server_idle_timeout.is_some(),
				"--server-quic-idle-timeout",
				"MOQ_SERVER_QUIC_IDLE_TIMEOUT",
			),
			(
				self.client_keep_alive.is_some(),
				"--client-quic-keep-alive",
				"MOQ_CLIENT_QUIC_KEEP_ALIVE",
			),
			(
				self.server_keep_alive.is_some(),
				"--server-quic-keep-alive",
				"MOQ_SERVER_QUIC_KEEP_ALIVE",
			),
			(
				self.client_mtu_discovery.is_some(),
				"--client-quic-mtu-discovery",
				"MOQ_CLIENT_QUIC_MTU_DISCOVERY",
			),
			(
				self.server_mtu_discovery.is_some(),
				"--server-quic-mtu-discovery",
				"MOQ_SERVER_QUIC_MTU_DISCOVERY",
			),
			(
				self.client_congestion_control.is_some(),
				"--client-quic-congestion-control",
				"MOQ_CLIENT_QUIC_CONGESTION_CONTROL",
			),
			(
				self.server_congestion_control.is_some(),
				"--server-quic-congestion-control",
				"MOQ_SERVER_QUIC_CONGESTION_CONTROL",
			),
			(self.client_qlog.is_some(), "--client-quic-qlog", "MOQ_CLIENT_QUIC_QLOG"),
			(self.server_qlog.is_some(), "--server-quic-qlog", "MOQ_SERVER_QUIC_QLOG"),
		] {
			if used {
				// `--client-quic-gso` -> `--quic-gso`, and the env var alongside it.
				let (_, knob) = old.split_once("-quic-").expect("a --<role>-quic-* spelling");
				let knob = match knob {
					"keep-alive" => "ping-interval",
					knob => knob,
				};
				let new = format!("--quic-{knob} / MOQ_QUIC_{}", knob.to_uppercase().replace('-', "_"));
				found.changed(old, Some(env), &new, SHARED);
			}
		}
		if self.keep_alive.is_some() {
			found.flag(
				"--quic-keep-alive",
				Some("MOQ_QUIC_KEEP_ALIVE"),
				"--quic-ping-interval / MOQ_QUIC_PING_INTERVAL",
			);
		}
		found
	}
}

impl Config {
	/// Every released role-prefixed spelling this config was parsed from, each
	/// paired with what replaced it.
	///
	/// A binary checks this before anything else and exits when it isn't empty. The
	/// old spellings are parsed so the process can name their replacement, not so it
	/// can honor them.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = self.legacy.deprecated();
		if self.keep_alive.is_some() {
			found.toml("quic.keep_alive", "quic.ping_interval", None);
		}
		found
	}

	/// Reject knobs this build can't honor, including limits QUIC cannot
	/// advertise. Called when the endpoint is built.
	pub fn validate(&self) -> crate::Result<()> {
		if self.keylog.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
			return Err(crate::Error::KeylogUnset);
		}
		self.validate_limits()
	}

	/// Reject limits QUIC cannot advertise, through kuic's own checks.
	fn validate_limits(&self) -> crate::Result<()> {
		use kuic::{ConfigError, LimitsError};

		// Zero credits nothing, so it would wedge the connection rather than tighten it, and
		// `Limits` would read it as unset. Refuse it here, where the message can name the knob.
		if self.max_streams == Some(0) {
			return Err(crate::Error::StreamsRange);
		}
		for (name, window) in [
			("receive_window", self.receive_window),
			("stream_receive_window", self.stream_receive_window),
			("send_window", self.send_window),
		] {
			if window == Some(0) {
				return Err(crate::Error::WindowRange(name));
			}
		}

		let resolved = self.resolve();
		let mut transport = kuic::transport::Config::default();
		transport.limits = resolved.limits();
		transport.idle_timeout = resolved.idle_timeout;
		match transport.validate() {
			Ok(()) => {}
			Err(ConfigError::Limits(LimitsError::MaxStreams)) => return Err(crate::Error::StreamsRange),
			Err(ConfigError::Limits(LimitsError::ReceiveWindow)) => {
				return Err(crate::Error::WindowRange("receive_window"));
			}
			Err(ConfigError::Limits(LimitsError::StreamReceiveWindow)) => {
				return Err(crate::Error::WindowRange("stream_receive_window"));
			}
			Err(ConfigError::Limits(LimitsError::PingInterval)) => return Err(crate::Error::PingIntervalZero),
			Err(ConfigError::IdleTimeout) => return Err(crate::Error::IdleTimeoutRange),
			Err(err) => unreachable!("only the limits, idle timeout, and PING interval are set: {err}"),
		}

		// Incomplete messages hold connection credit until they are complete.
		match self.receive_window {
			Some(window) if window < moq_net::transport::MIN_RECEIVE_WINDOW => Err(
				crate::Error::ReceiveWindowTooSmall(moq_net::transport::MIN_RECEIVE_WINDOW),
			),
			_ => Ok(()),
		}
	}

	/// The per-connection knobs with defaults applied, ready to hand to a backend.
	///
	/// Reads the canonical fields only, so check [`deprecated`](Self::deprecated)
	/// first when the config came from a parser: a released spelling would show up
	/// here as the default rather than the value that was written.
	pub fn resolve(&self) -> Resolved {
		let idle_timeout = self.idle_timeout.map_or(Some(DEFAULT_IDLE_TIMEOUT), Into::into);
		// Unset stays unset: the backend derives it from the effective idle timeout.
		let ping_interval = self.ping_interval.map(Into::into);

		Resolved {
			max_streams: self.max_streams.unwrap_or(DEFAULT_MAX_STREAMS),
			max_local_streams: self.max_local_streams,
			gso: self.gso,
			idle_timeout,
			qmux_idle_timeout: self.idle_timeout.map_or(Some(DEFAULT_QMUX_IDLE_TIMEOUT), Into::into),
			ping_interval,
			mtu_discovery: self.mtu_discovery.unwrap_or(true),
			congestion_control: self.congestion_control.clone().unwrap_or_default(),
			receive_window: self.receive_window.unwrap_or(DEFAULT_RECEIVE_WINDOW),
			stream_receive_window: self.stream_receive_window.unwrap_or(DEFAULT_STREAM_RECEIVE_WINDOW),
			initial_bidi_window: None,
			send_window: self.send_window.unwrap_or(DEFAULT_SEND_WINDOW),
			qlog: self.qlog.clone(),
			keylog: self.keylog.clone(),
		}
	}
}

/// Every knob at its default, which is what an untouched [`Config`] resolves to.
impl Default for Resolved {
	fn default() -> Self {
		Config::default().resolve()
	}
}

/// A resolved view of the per-connection knobs (defaults filled in), shared by
/// the dial and accept paths so backends apply them the same way regardless of role.
///
/// The backends consume it, and [`Config::resolve`] produces it. [`Resolved::default`]
/// is therefore the canonical statement of what every QUIC knob defaults to, which is
/// what a UI should show rather than repeating the numbers.
///
/// Non-exhaustive because it gains a field for every knob [`Config`] gains, so build it
/// from [`Config::resolve`] or [`Resolved::default`] rather than a struct literal.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Resolved {
	/// Max concurrent streams (bidi and uni).
	pub max_streams: u64,
	/// Max concurrent streams this side may open, or `None` to follow [`Self::max_streams`].
	pub max_local_streams: Option<std::num::NonZeroU64>,
	/// GSO override, or `None` to leave the backend default (on).
	pub gso: Option<bool>,
	/// Idle timeout, or `None` to keep a silent peer forever.
	pub idle_timeout: Option<Duration>,
	/// A QMux session's idle timeout: [`Self::idle_timeout`] when it was set, else
	/// [`DEFAULT_QMUX_IDLE_TIMEOUT`].
	pub(crate) qmux_idle_timeout: Option<Duration>,
	/// PING interval, or `None` to derive it from the effective idle timeout with
	/// [`kuic::transport::ping_interval`]. [`Self::limits`] carries it.
	///
	/// Unset by default, since the interval depends on the peer's idle timeout.
	pub ping_interval: Option<Duration>,
	/// Whether to run path MTU discovery.
	pub mtu_discovery: bool,
	/// Congestion control algorithm, defaulting to [`CongestionControl::Kbr`].
	pub congestion_control: CongestionControl,
	/// Connection-wide receive window in bytes, defaulting to [`DEFAULT_RECEIVE_WINDOW`].
	///
	/// The windows are resolved here rather than by each backend, whose own defaults
	/// differ (kuic's per-stream and send windows), so every runtime
	/// honors the same `[quic]` section.
	pub receive_window: u64,
	/// Per-stream receive window in bytes, defaulting to [`DEFAULT_STREAM_RECEIVE_WINDOW`].
	pub stream_receive_window: u64,
	/// What a bidirectional stream may receive before anything reads it, in bytes, or `None` for all
	/// of its window. No setting: whoever runs links over the connection sets it.
	pub initial_bidi_window: Option<std::num::NonZeroU64>,
	/// Cap on outgoing data held until acknowledged, in bytes, defaulting to [`DEFAULT_SEND_WINDOW`].
	pub send_window: u64,
	/// Directory to write qlog traces into, or `None` to not capture them.
	pub qlog: Option<PathBuf>,
	/// The explicit file to append TLS session secrets to, or `None` to disable logging.
	pub keylog: Option<PathBuf>,
}

impl Resolved {
	/// The directory to write qlog traces into, if any.
	pub(crate) fn qlog_dir(&self) -> Option<&std::path::Path> {
		self.qlog.as_deref()
	}

	/// The flow-control limits and PING interval as kuic and qmux spell them.
	pub fn limits(&self) -> kuic::Limits {
		use std::num::NonZeroU64;

		let mut limits = kuic::Limits::default();
		limits.max_streams = NonZeroU64::new(self.max_streams);
		limits.max_local_streams = self.max_local_streams;
		limits.receive_window = NonZeroU64::new(self.receive_window);
		limits.stream_receive_window = NonZeroU64::new(self.stream_receive_window);
		limits.initial_bidi_window = self.initial_bidi_window;
		limits.send_window = NonZeroU64::new(self.send_window);
		limits.ping_interval = self.ping_interval;
		limits
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// QUIC carries `max_idle_timeout` as a varint of milliseconds, so anything past this
	/// can't go on the wire.
	const MAX_IDLE_TIMEOUT: Duration = Duration::from_millis((1 << 62) - 1);

	/// The largest value a QUIC varint can carry.
	const MAX_VARINT: u64 = (1 << 62) - 1;

	/// The largest stream limit QUIC can advertise, 2^60.
	const MAX_STREAMS: u64 = 1 << 60;
	/// A minimal parser so we can exercise the `--quic-*` args (and the legacy
	/// role-prefixed spellings) in isolation.
	#[derive(usage_rs::Cli)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(settings)]
	struct Cli {
		#[usage(flatten)]
		quic: Config,
	}

	fn parse(args: &[&str]) -> Config {
		let mut argv = vec![std::ffi::OsString::from("test")];
		argv.extend(args.iter().map(std::ffi::OsString::from));
		let argv: Vec<_> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
		Cli::try_parse_from(&argv).expect("valid test arguments").quic
	}

	/// The parse error rendered as the process would print it.
	fn try_parse(args: &[&str]) -> Result<Config, String> {
		let mut argv = vec![std::ffi::OsString::from("test")];
		argv.extend(args.iter().map(std::ffi::OsString::from));
		let argv: Vec<_> = argv.iter().map(std::ffi::OsString::as_os_str).collect();
		Cli::try_parse_from(&argv)
			.map(|cli| cli.quic)
			.map_err(|err| usage_rs::render_failure(Cli::spec(), &argv, &err))
	}

	#[test]
	fn defaults_apply_when_unset() {
		assert!(Config::default().idle_timeout.is_none());
		assert!(Config::default().ping_interval.is_none());
		let quic = Config::default().resolve();
		assert_eq!(quic.max_streams, DEFAULT_MAX_STREAMS);
		assert_eq!(quic.idle_timeout, Some(DEFAULT_IDLE_TIMEOUT));
		assert_eq!(quic.ping_interval, None);
		assert!(quic.mtu_discovery);
		assert_eq!(quic.gso, None);
		assert!(quic.keylog.is_none());
	}

	/// Against a peer whose idle timeout is no shorter than ours.
	#[test]
	fn ping_interval_derives_from_the_idle_timeout() {
		let derived = |quic: Resolved| kuic::transport::ping_interval(quic.ping_interval, quic.idle_timeout);
		// Zero idle seconds stands for `none`.
		let interval = |idle: u64, ping_interval: Option<Duration>| {
			derived(
				Config {
					idle_timeout: Some((idle > 0).then(|| Duration::from_secs(idle)).into()),
					ping_interval: ping_interval.map(Into::into),
					..Default::default()
				}
				.resolve(),
			)
		};
		assert_eq!(derived(Resolved::default()), Duration::from_secs(3));
		assert_eq!(interval(30, None), Duration::from_secs(9));
		assert_eq!(interval(0, None), Duration::from_secs(9));
		assert_eq!(interval(10, Some(Duration::from_secs(5))), Duration::from_secs(5));
		assert_eq!(interval(10, Some(Duration::from_secs(20))), Duration::from_secs(3));
		assert_eq!(interval(0, Some(Duration::from_secs(20))), Duration::from_secs(20));
	}

	/// Each algorithm is spelled the same on the CLI, in TOML, and through `FromStr`,
	/// and unset resolves to KBR.
	#[test]
	fn congestion_control_parses_by_algorithm_name() {
		for (word, algorithm) in [
			("kbr", CongestionControl::Kbr),
			("bbr", CongestionControl::Bbr),
			("cubic", CongestionControl::Cubic),
			("unlimited", CongestionControl::Unlimited),
		] {
			let quic = parse(&["--quic-congestion-control", word]);
			assert_eq!(quic.congestion_control, Some(algorithm.clone()));
			let quic: Config = toml::from_str(&format!("congestion_control = \"{word}\"")).expect("parse");
			assert_eq!(quic.congestion_control, Some(algorithm.clone()));
			assert_eq!(word.to_uppercase().parse(), Ok(algorithm));
		}
		assert_eq!(Resolved::default().congestion_control, CongestionControl::Kbr);
	}

	/// The released family names are refused rather than aliased, with an error that
	/// names every algorithm, so a deployed config learns the new spelling.
	#[test]
	fn congestion_control_family_names_are_refused() {
		for family in ["loss", "delay", "none"] {
			let err = try_parse(&["--quic-congestion-control", family]).expect_err(family);
			for name in ["kbr", "bbr", "cubic", "unlimited"] {
				assert!(err.contains(name), "{family}: {err}");
			}
			let err = toml::from_str::<Config>(&format!("congestion_control = \"{family}\""))
				.expect_err(family)
				.to_string();
			for name in ["kbr", "bbr", "cubic", "unlimited"] {
				assert!(err.contains(name), "{family}: {err}");
			}
			let err = family.parse::<CongestionControl>().expect_err(family);
			for name in ["kbr", "bbr", "cubic", "unlimited"] {
				assert!(err.contains(name), "{family}: {err}");
			}
		}
	}

	/// An application's own controller has no text form: no CLI, TOML, or `FromStr` word
	/// names it, the CLI lists only the named algorithms, and serializing it fails rather than
	/// writing a named one.
	#[test]
	fn custom_congestion_control_has_no_text_form() {
		use usage_rs::argv::spec::ValueEnum;

		assert_eq!(CongestionControl::CHOICES, ["kbr", "bbr", "cubic", "unlimited"]);
		let named: Vec<_> = CongestionControl::NAMED.iter().map(|(name, ..)| *name).collect();
		assert_eq!(named, CongestionControl::CHOICES);
		let details: Vec<_> = CongestionControl::DETAILS.iter().map(|detail| detail.value).collect();
		assert_eq!(details, CongestionControl::CHOICES);

		for word in ["custom", "Custom"] {
			assert!(try_parse(&["--quic-congestion-control", word]).is_err(), "{word}");
			assert!(
				toml::from_str::<Config>(&format!("congestion_control = \"{word}\"")).is_err(),
				"{word}"
			);
			assert!(word.parse::<CongestionControl>().is_err(), "{word}");
		}

		let mut quic = Config {
			congestion_control: Some(CongestionControl::Unlimited),
			..Default::default()
		};
		assert!(toml::to_string(&quic).is_ok());
		quic.congestion_control = Some(CongestionControl::Custom(std::sync::Arc::new(kongest::Unlimited)));
		assert!(toml::to_string(&quic).is_err());
	}

	/// `Custom` compares and hashes by its `Arc`, so a clone matches and another factory doesn't.
	#[test]
	fn custom_congestion_control_compares_by_pointer() {
		use std::hash::BuildHasher;

		let state = std::hash::RandomState::new();
		let hash = |value: &CongestionControl| state.hash_one(value);

		let one = CongestionControl::Custom(std::sync::Arc::new(kongest::Unlimited));
		let other = CongestionControl::Custom(std::sync::Arc::new(kongest::cubic::Config::default()));
		assert_eq!(one, one.clone());
		assert_eq!(hash(&one), hash(&one.clone()));
		assert_ne!(one, other);
		assert_ne!(one, CongestionControl::Unlimited);
		assert_eq!(CongestionControl::Cubic, CongestionControl::Cubic);
		assert_eq!(hash(&CongestionControl::Cubic), hash(&CongestionControl::Cubic));
		assert_ne!(CongestionControl::Cubic, CongestionControl::Bbr);
	}

	/// Every old role-prefixed spelling parses into a hidden field and is reported,
	/// never applied. The canonical knob stays unset, so a caller that skipped the
	/// check gets the default rather than a value it can't see.
	#[test]
	fn released_spellings_are_reported_not_applied() {
		let quic = parse(&["--client-quic-max-streams", "2048"]);
		assert_eq!(quic.max_streams, None);
		assert_eq!(quic.resolve().max_streams, DEFAULT_MAX_STREAMS);

		let reported = quic.deprecated().to_string();
		assert!(
			reported.contains(
				"--client-quic-max-streams / MOQ_CLIENT_QUIC_MAX_STREAMS -> --quic-max-streams / MOQ_QUIC_MAX_STREAMS"
			),
			"{reported}"
		);
		// The rename also widened what the knob covers, which the line has to say.
		assert!(reported.contains("dialed and accepted"), "{reported}");
	}

	/// The released keep-alive spellings are reported, never applied, on the command
	/// line, in the environment's place, and in a config file.
	#[test]
	fn released_keep_alive_names_ping_interval() {
		let quic = parse(&["--quic-keep-alive", "2s"]);
		assert_eq!(quic.ping_interval, None);
		let reported = quic.deprecated().to_string();
		assert!(
			reported
				.contains("--quic-keep-alive / MOQ_QUIC_KEEP_ALIVE -> --quic-ping-interval / MOQ_QUIC_PING_INTERVAL"),
			"{reported}"
		);

		let quic: Config = toml::from_str("keep_alive = \"2s\"").expect("parse");
		assert_eq!(quic.resolve().ping_interval, None);
		let reported = quic.deprecated().to_string();
		assert!(reported.contains("quic.keep_alive -> quic.ping_interval"), "{reported}");
	}

	/// The QUIC replacements are built from the flag name rather than written out,
	/// so a knob whose canonical spelling drifts would send someone to a flag that
	/// does not exist. Check every one against the parser.
	#[test]
	fn every_replacement_is_a_real_flag() {
		let canonical: std::collections::HashSet<String> = Cli::spec()
			.root
			.flags()
			.iter()
			.flat_map(|flag| flag.flag().longs.iter().map(|long| format!("--{long}")))
			.collect();
		let envs: std::collections::HashSet<String> = Cli::spec()
			.root
			.flags()
			.iter()
			.filter_map(|flag| flag.env().map(str::to_owned))
			.collect();

		for args in [
			["--client-quic-max-streams", "1"],
			["--server-quic-max-streams", "1"],
			["--client-quic-gso", "false"],
			["--server-quic-gso", "false"],
			["--client-quic-idle-timeout", "1s"],
			["--server-quic-idle-timeout", "1s"],
			["--client-quic-keep-alive", "1s"],
			["--server-quic-keep-alive", "1s"],
			["--client-quic-mtu-discovery", "false"],
			["--server-quic-mtu-discovery", "false"],
			["--client-quic-congestion-control", "loss"],
			["--server-quic-congestion-control", "loss"],
			["--client-quic-qlog", "/tmp/qlog"],
			["--server-quic-qlog", "/tmp/qlog"],
		] {
			// The booleans take `=`; the rest take a separate value.
			let spelled = format!("{}={}", args[0], args[1]);
			let reported = parse(&[&spelled]).deprecated().to_string();

			let (_, replacement) = reported.split_once(" -> ").expect("a migration line");
			let (flag, rest) = replacement.split_once(" / ").expect("flag and env");
			let env = rest.split_whitespace().next().expect("env");

			assert!(canonical.contains(flag), "{flag} is not a flag ({reported})");
			assert!(envs.contains(env), "{env} is not an env var ({reported})");
		}
	}

	/// Both role prefixes map onto the one shared knob, and each is named.
	#[test]
	fn both_role_prefixes_are_reported() {
		let reported = parse(&["--client-quic-gso=false", "--server-quic-qlog", "/tmp/qlog"])
			.deprecated()
			.to_string();
		assert!(reported.contains("--client-quic-gso"), "{reported}");
		assert!(reported.contains("--quic-gso / MOQ_QUIC_GSO"), "{reported}");
		assert!(reported.contains("--server-quic-qlog"), "{reported}");
		assert!(reported.contains("--quic-qlog / MOQ_QUIC_QLOG"), "{reported}");
	}

	/// The backends convert this duration with an infallible-by-panic `expect`, and the
	/// value arrives from a TOML file or a C caller, so validation has to catch it here.
	/// `none` turns the idle timeout off and unset derives the PING interval; a zero
	/// either, which used to mean one of those, is refused.
	#[test]
	fn zero_timers_are_refused() {
		let idle = Config {
			idle_timeout: Some(Duration::ZERO.into()),
			..Default::default()
		};
		assert!(matches!(idle.validate(), Err(crate::Error::IdleTimeoutRange)));
		let ping = Config {
			ping_interval: Some(Duration::ZERO.into()),
			..Default::default()
		};
		assert!(matches!(ping.validate(), Err(crate::Error::PingIntervalZero)));
		let off = Config {
			idle_timeout: Some(crate::cli::Bound::NONE),
			..Default::default()
		};
		assert!(off.validate().is_ok());
		assert_eq!(off.resolve().idle_timeout, None);
	}

	#[test]
	fn idle_timeout_beyond_the_varint_is_rejected() {
		let over = Config {
			idle_timeout: Some((MAX_IDLE_TIMEOUT + Duration::from_millis(1)).into()),
			..Default::default()
		};
		assert!(matches!(over.validate(), Err(crate::Error::IdleTimeoutRange)));

		let saturated = Config {
			idle_timeout: Some((Duration::from_millis(u64::MAX)).into()),
			..Default::default()
		};
		assert!(matches!(saturated.validate(), Err(crate::Error::IdleTimeoutRange)));

		let at_limit = Config {
			idle_timeout: Some((MAX_IDLE_TIMEOUT).into()),
			..Default::default()
		};
		assert!(at_limit.validate().is_ok());
	}

	/// An unset window resolves to our default, so every backend applies the same one.
	#[test]
	fn windows_resolve_per_field() {
		let unset = Config::default().resolve();
		assert_eq!(unset.receive_window, DEFAULT_RECEIVE_WINDOW);
		assert_eq!(unset.stream_receive_window, DEFAULT_STREAM_RECEIVE_WINDOW);
		assert_eq!(unset.send_window, DEFAULT_SEND_WINDOW);

		let set = Config {
			receive_window: Some(64 << 20),
			stream_receive_window: Some(8 << 20),
			send_window: Some(32 << 20),
			..Default::default()
		}
		.resolve();
		assert_eq!(set.receive_window, 64 << 20);
		assert_eq!(set.stream_receive_window, 8 << 20);
		assert_eq!(set.send_window, 32 << 20);
	}

	/// A zero window credits nothing, so it would wedge the connection rather than
	/// tighten it. Reject it here, where the message can name the knob.
	#[test]
	fn zero_windows_are_rejected() {
		for (name, config) in [
			(
				"receive_window",
				Config {
					receive_window: Some(0),
					..Default::default()
				},
			),
			(
				"stream_receive_window",
				Config {
					stream_receive_window: Some(0),
					..Default::default()
				},
			),
			(
				"send_window",
				Config {
					send_window: Some(0),
					..Default::default()
				},
			),
		] {
			let err = config.validate().expect_err("a zero window must be refused");
			assert!(matches!(err, crate::Error::WindowRange(knob) if knob == name), "{err}");
		}
	}

	/// Incomplete messages hold connection credit, so a connection window that can't fit
	/// the largest one could stall it forever, so `[quic]` refuses it.
	#[test]
	fn the_receive_window_fits_the_largest_message() {
		let min = moq_net::transport::MIN_RECEIVE_WINDOW;
		let config = |window| Config {
			receive_window: Some(window),
			..Default::default()
		};
		assert!(matches!(
			config(min - 1).validate(),
			Err(crate::Error::ReceiveWindowTooSmall(got)) if got == min
		));
		assert!(config(min).validate().is_ok());
	}

	/// The receive windows go on the wire as transport parameters, so they have to fit
	/// a varint. The send window is local bookkeeping and does not.
	#[test]
	fn receive_windows_must_fit_a_varint() {
		let over = Config {
			receive_window: Some(MAX_VARINT + 1),
			..Default::default()
		};
		assert!(matches!(
			over.validate(),
			Err(crate::Error::WindowRange("receive_window"))
		));

		let over = Config {
			stream_receive_window: Some(u64::MAX),
			..Default::default()
		};
		assert!(matches!(
			over.validate(),
			Err(crate::Error::WindowRange("stream_receive_window"))
		));

		let at_limit = Config {
			receive_window: Some(MAX_VARINT),
			stream_receive_window: Some(MAX_VARINT),
			send_window: Some(u64::MAX),
			..Default::default()
		};
		assert!(at_limit.validate().is_ok());
	}

	/// A MAX_STREAMS past 2^60 is a frame encoding error at the peer, and zero lets
	/// the peer open nothing, so `[quic]` refuses both.
	#[test]
	fn stream_limits_must_fit_a_stream_id() {
		for max_streams in [0, MAX_STREAMS + 1] {
			let over = Config {
				max_streams: Some(max_streams),
				..Default::default()
			};
			assert!(
				matches!(over.validate(), Err(crate::Error::StreamsRange)),
				"{max_streams}"
			);
		}
		for max_streams in [1, MAX_STREAMS] {
			let at_limit = Config {
				max_streams: Some(max_streams),
				..Default::default()
			};
			assert!(at_limit.validate().is_ok(), "{max_streams}");
		}
	}

	/// `max_local_streams` reaches kuic apart from `max_streams`, stays unset by default so kuic
	/// follows that one, and refuses zero.
	#[test]
	fn local_streams_are_a_separate_limit() {
		assert_eq!(Config::default().resolve().limits().max_local_streams, None);

		let limits = parse(&["--quic-max-streams=100", "--quic-max-local-streams=4096"])
			.resolve()
			.limits();
		assert_eq!(limits.max_streams, std::num::NonZeroU64::new(100));
		assert_eq!(limits.max_local_streams, std::num::NonZeroU64::new(4096));

		assert!(toml::from_str::<Config>("max_local_streams = 0").is_err());
	}
}

#[cfg(test)]
mod duration_tests {
	use super::*;
	crate::cli::duration::test_config_duration!(
		idle_timeout_set_in_code_beats_parser_default,
		Config,
		idle_timeout,
		"--quic-idle-timeout",
		|c: &Config| c.resolve().idle_timeout,
		Some
	);
	crate::cli::duration::test_config_duration!(
		ping_interval_set_in_code_beats_parser_default,
		Config,
		ping_interval,
		"--quic-ping-interval",
		|c: &Config| c.resolve().ping_interval,
		Some
	);
}
