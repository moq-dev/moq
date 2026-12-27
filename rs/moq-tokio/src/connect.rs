//! The dial side of an endpoint: where to connect and how to get there.
//!
//! [`Addrs`] is the peer's address list, [`Config`] is how to reach it, and the
//! accept side lives in [`crate::listen`].

use crate::Backoff;
use crate::connection::Handover;
use std::net;
use url::Url;

/// Maximum time for one dial, unless overridden by `--connect-timeout`.
pub(crate) const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long to wait before also dialing the next resolved address, unless overridden
/// by `--connect-race`. RFC 8305's recommended Connection Attempt Delay.
///
/// Lives here rather than in [`crate::failover`], which is compiled only for the
/// transports that dial an address themselves: the resolved default is config, so
/// [`Config::resolve`] has to answer in every build.
pub(crate) const DEFAULT_RACE: std::time::Duration = std::time::Duration::from_millis(250);

/// How long the first candidate waits for the full DNS answer before settling for
/// the IPv4-only one, unless overridden by `--connect-resolution-delay`. RFC 8305's
/// recommended Resolution Delay.
///
/// Lives here for the same reason as [`DEFAULT_RACE`].
pub(crate) const DEFAULT_RESOLUTION_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// Invalid input when parsing a connection target or pinning its addresses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// No transport destination was supplied.
	#[error("pinned target has no socket addresses")]
	EmptyAddresses,
	/// This transport does not support pinned socket addresses.
	#[error("scheme {0} does not support pinned socket addresses")]
	UnsupportedScheme(String),
	/// The URL cannot identify the TLS peer or request authority.
	#[error("pinned target URL has no host")]
	MissingHost,
	/// The URL could not be parsed. Only the reason is included, since the URL may contain credentials.
	#[error("invalid URL: {0}")]
	InvalidUrl(String),
}

/// A peer URL with optional fixed socket addresses for its transport dials.
///
/// Parsing a URL string is equivalent to passing the parsed URL to [`Addr::new`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addr {
	url: Url,
	resolved: Option<Vec<net::SocketAddr>>,
}

impl Addr {
	/// Resolve this URL normally when dialing it.
	pub fn new(url: Url) -> Self {
		Self { url, resolved: None }
	}

	/// Dial only these addresses, retaining the URL for TLS and request authority.
	///
	/// Returns an error for an empty list, unsupported scheme, or missing host. Fixed addresses
	/// survive reconnects; peer redirects are refused. Use [`Connection::set_addrs`](crate::Connection::set_addrs)
	/// to replace the fixed addresses on a live connection.
	pub fn pinned(url: Url, addrs: impl IntoIterator<Item = net::SocketAddr>) -> Result<Self, Error> {
		if !matches!(url.scheme(), "https" | "wss" | "moqt" | "moql") {
			return Err(Error::UnsupportedScheme(url.scheme().to_owned()));
		}
		if url.host().is_none() {
			return Err(Error::MissingHost);
		}
		let addrs: Vec<_> = addrs.into_iter().collect();
		if addrs.is_empty() {
			return Err(Error::EmptyAddresses);
		}
		Ok(Self {
			url,
			resolved: Some(addrs),
		})
	}

	/// The original URL, including its request path and credentials.
	pub fn url(&self) -> &Url {
		&self.url
	}

	/// The fixed addresses, or `None` when dialing resolves the URL normally.
	pub fn addresses(&self) -> Option<&[net::SocketAddr]> {
		self.resolved.as_deref()
	}

	/// The same peer and addresses, requested at `url`.
	pub(crate) fn with_url(&self, url: Url) -> Self {
		Self {
			url,
			resolved: self.resolved.clone(),
		}
	}
}

impl From<Url> for Addr {
	fn from(url: Url) -> Self {
		Self::new(url)
	}
}

impl std::str::FromStr for Addr {
	type Err = Error;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		Url::parse(value)
			.map(Self::new)
			.map_err(|error| Error::InvalidUrl(error.to_string()))
	}
}

impl moq_net::reconnect::Target for Addr {
	fn url(&self) -> &Url {
		&self.url
	}

	fn fixed(&self) -> bool {
		self.resolved.is_some()
	}
}

/// One or more addresses for the same peer, tried in order until one connects.
///
/// [`crate::Client::connect`] accepts a [`Url`] directly. For a string, parse a single
/// URL into [`Addrs`] and use [`Addrs::or`] to add any fallbacks.
///
/// ```
/// let peer = "https://relay.example.com/anon".parse::<moq_tokio::Addrs>()?;
/// # Ok::<(), moq_tokio::connect::Error>(())
/// ```
///
/// Non-empty by construction, so a connection always has somewhere to dial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addrs(
	/// Never empty: every constructor takes at least one URL.
	Vec<Addr>,
);

impl Addrs {
	/// A peer reachable at one address.
	pub fn new(addr: impl Into<Addr>) -> Self {
		Self(vec![addr.into()])
	}

	/// Add a fallback, tried only when everything before it fails.
	pub fn or(mut self, addr: impl Into<Addr>) -> Self {
		self.0.push(addr.into());
		self
	}

	/// Collect addresses in dial order, or `None` when there are none.
	///
	/// The `None` is where an empty candidate list has to be dealt with: a peer
	/// that advertised no reachable address is not something to dial and retry,
	/// it's something to skip.
	pub fn collect<A: Into<Addr>>(urls: impl IntoIterator<Item = A>) -> Option<Self> {
		let urls: Vec<Addr> = urls.into_iter().map(Into::into).collect();
		(!urls.is_empty()).then_some(Self(urls))
	}

	/// The addresses, in the order they are dialed. Never empty.
	pub fn as_slice(&self) -> &[Addr] {
		&self.0
	}
}

/// Preferred dial socket when `--connect-bind` is unset.
fn default_bind() -> net::SocketAddr {
	"[::]:0".parse().unwrap()
}

/// The `--client-*` flags from before the dial side was named `connect`.
///
/// Still parsed, and still carrying their original env vars, so a process can name
/// the replacement and stop. Nothing reads the values: see [`Config::deprecated`].
#[derive(Clone, Debug, Default, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(
		name = "client-connect",
		long = "client-connect",
		env = "MOQ_CLIENT_CONNECT",
		hide = true
	)]
	url: Option<Url>,

	#[usage(name = "client-bind", long = "client-bind", env = "MOQ_CLIENT_BIND", hide = true)]
	bind: Option<net::SocketAddr>,

	#[usage(
		name = "client-connect-timeout",
		long = "client-connect-timeout",
		env = "MOQ_CLIENT_CONNECT_TIMEOUT",
		hide = true
	)]
	timeout: Option<crate::cli::Duration>,

	#[usage(
		name = "client-failover-delay",
		long = "client-failover-delay",
		env = "MOQ_CLIENT_FAILOVER_DELAY",
		hide = true
	)]
	race: Option<crate::cli::Duration>,

	#[usage(
		name = "client-resolution-delay",
		long = "client-resolution-delay",
		env = "MOQ_CLIENT_RESOLUTION_DELAY",
		hide = true
	)]
	resolution_delay: Option<crate::cli::Duration>,

	#[usage(
		name = "client-reconnect",
		long = "client-reconnect",
		env = "MOQ_CLIENT_RECONNECT",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
		hide = true,
	)]
	reconnect: Option<bool>,

	#[usage(
		name = "client-version",
		long = "client-version",
		env = "MOQ_CLIENT_VERSION",
		hide = true
	)]
	version: Vec<moq_net::Version>,
}

impl Legacy {
	/// The released spellings in use, each paired with what replaced it.
	fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = crate::cli::Deprecated::default();
		if self.url.is_some() {
			found.flag(
				"--client-connect",
				Some("MOQ_CLIENT_CONNECT"),
				"--connect / MOQ_CONNECT",
			);
		}
		if self.bind.is_some() {
			found.flag(
				"--client-bind",
				Some("MOQ_CLIENT_BIND"),
				"--connect-bind / MOQ_CONNECT_BIND",
			);
		}
		if self.timeout.is_some() {
			found.flag(
				"--client-connect-timeout",
				Some("MOQ_CLIENT_CONNECT_TIMEOUT"),
				"--connect-timeout / MOQ_CONNECT_TIMEOUT",
			);
		}
		if self.race.is_some() {
			found.flag(
				"--client-failover-delay",
				Some("MOQ_CLIENT_FAILOVER_DELAY"),
				"--connect-race / MOQ_CONNECT_RACE",
			);
		}
		if self.resolution_delay.is_some() {
			found.flag(
				"--client-resolution-delay",
				Some("MOQ_CLIENT_RESOLUTION_DELAY"),
				"--connect-resolution-delay / MOQ_CONNECT_RESOLUTION_DELAY",
			);
		}
		if self.reconnect.is_some() {
			found.changed(
				"--client-reconnect",
				Some("MOQ_CLIENT_RECONNECT"),
				"Client::with_reconnect(bool)",
				"native API only; CLI clients always reconnect",
			);
		}
		if !self.version.is_empty() {
			found.flag(
				"--client-version",
				Some("MOQ_CLIENT_VERSION"),
				"--connect-version / MOQ_CONNECT_VERSION",
			);
		}
		found
	}
}

impl From<Addr> for Addrs {
	fn from(addr: Addr) -> Self {
		Self::new(addr)
	}
}

impl From<Url> for Addrs {
	fn from(url: Url) -> Self {
		Self::new(url)
	}
}

impl std::str::FromStr for Addrs {
	type Err = Error;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		value.parse::<Addr>().map(Self::new)
	}
}

/// A dial URL reduced to the part that names the peer, for logs and errors.
///
/// A dial URL's path and query are exactly where credentials live: `?jwt=` on a
/// relay dial, and a LAN mesh membership proof, which rides as a path segment
/// because raw QUIC has no headers to put it in. Formatting one into a log line
/// puts a replayable credential wherever logs are shipped, so nothing outside
/// this type formats a dial `Url` directly.
///
/// Dropping both rather than redacting known-secret spellings is deliberate: a
/// denylist only covers the credentials that exist today, and the next one to be
/// added would leak until someone remembered to extend it.
pub(crate) struct Endpoint<'a>(pub &'a Url);

impl std::fmt::Display for Endpoint<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}://", self.0.scheme())?;
		let Some(host) = self.0.host_str() else {
			// Only a Unix socket uses its path as the address. Other URLs can
			// reach a config trace before the dial rejects a missing host.
			if self.0.scheme() == "unix" {
				f.write_str(self.0.path())?;
			}
			return Ok(());
		};
		write!(f, "{host}")?;
		match self.0.port() {
			Some(port) => write!(f, ":{port}"),
			None => Ok(()),
		}
	}
}

/// Error returned when connection setup fails for a terminal auth reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectError {
	/// The server rejected the credentials (HTTP 401). Retrying with the same
	/// token will fail again.
	#[error("unauthorized")]
	Unauthorized,

	/// The credentials were understood but don't grant access to this path
	/// (HTTP 403).
	#[error("forbidden")]
	Forbidden,
}

impl ConnectError {
	/// Only WebTransport and WebSocket carry an HTTP status.
	pub(crate) fn from_status_u16(status: u16) -> Option<Self> {
		match status {
			401 => Some(Self::Unauthorized),
			403 => Some(Self::Forbidden),
			_ => None,
		}
	}

	/// Whether this is an authentication failure, meaning a retry is pointless
	/// until the credentials change.
	pub fn is_auth(&self) -> bool {
		matches!(self, Self::Unauthorized | Self::Forbidden)
	}
}

#[cfg(test)]
mod test;

/// How to dial a peer: the template every dial starts from, whatever peer it reaches.
///
/// Derives [`usage_rs::Args`], so flatten it into a binary's own parser with
/// `#[usage(flatten)]`. Which peer to dial is a [`Target`]; a binary that dials one
/// peer flattens both as a [`Peer`]. The accept side is [`crate::listen::Config`].
#[derive(Clone, Debug, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Send from this local UDP address. Defaults to an ephemeral dual-stack port,
	/// or IPv4 when IPv6 is unavailable. An explicit address must bind as given.
	///
	/// With port 0, each failed dial round gives the reconnecting connection a fresh port
	/// for its next round. Established sessions keep their sockets; a nonzero port never
	/// changes. The default [retry window](Backoff::timeout) retries forever; a window set
	/// shorter than one round ends the connection before the fresh port is used.
	///
	/// Kept optional because the compatibility fold must distinguish an explicit
	/// wildcard bind from an unset bind.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "connect-bind",
		long = "connect-bind",
		env = "MOQ_CONNECT_BIND",
		setting = "connect.bind"
	)]
	pub bind: Option<net::SocketAddr>,

	/// Delay before also dialing the next resolved address (Happy Eyeballs).
	///
	/// When DNS returns multiple addresses, attempts alternate between IPv6 and
	/// IPv4, each starting this long after the previous one (or immediately when
	/// it fails), and the first connection to complete wins. `0s` dials every
	/// address at once. Defaults to 250ms. Applies to every dial that resolves a host.
	///
	/// This staggers the attempts within one connect; `--connect-timeout` bounds that
	/// call as a whole.
	#[usage(
		name = "connect-race",
		long = "connect-race",
		env = "MOQ_CONNECT_RACE",
		setting = "connect.race"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub race: Option<crate::cli::Duration>,

	/// The released `failover_delay` key, kept so [`deprecated`](Self::deprecated) can name [`race`](Self::race).
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) failover_delay: Option<crate::cli::Duration>,

	/// Delay before dialing an IPv4 address while the full DNS answer is outstanding.
	///
	/// A dial runs the usual all-families lookup alongside an IPv4-only one that
	/// answers without waiting for the AAAA record, and starts on the first answer.
	/// The full answer is authoritative, including which family to try first, so
	/// this is how long the IPv4-only one waits for it before going ahead alone.
	/// Defaults to 50ms; `0s` dials as soon as any address resolves.
	#[usage(
		name = "connect-resolution-delay",
		long = "connect-resolution-delay",
		env = "MOQ_CONNECT_RESOLUTION_DELAY",
		setting = "connect.resolution_delay"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resolution_delay: Option<crate::cli::Duration>,

	/// Maximum time for one connect, covering the dial and the MoQ
	/// handshake. Defaults to 30 seconds; `none` waits forever, and zero is refused.
	///
	/// This has to live above the transports rather than inside one: each bounds its
	/// own dial, but the MoQ handshake that follows has no deadline of its own, so a
	/// peer that connects and then never speaks would hang the whole connect. The reconnect loop only re-arms
	/// its backoff between attempts, so an attempt that never returns stalls the
	/// retry loop indefinitely.
	#[usage(
		name = "connect-timeout",
		long = "connect-timeout",
		env = "MOQ_CONNECT_TIMEOUT",
		setting = "connect.timeout"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout: Option<crate::cli::Bound>,

	/// Restrict the client to specific MoQ protocol version(s).
	///
	/// By default, the client offers every supported version except the partial
	/// `moq-transport-23`, newest first, and lets the server choose.
	/// Use this to force a specific version, e.g. `--connect-version moq-lite-02`.
	/// Can be specified multiple times to offer a subset of versions.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[usage(
		name = "connect-version",
		delimiter = ',',
		long = "connect-version",
		env = "MOQ_CONNECT_VERSION",
		setting = "connect.version",
		choices(
			"moq-lite-01",
			"moq-lite-02",
			"moq-lite-03",
			"moq-lite-04",
			"moq-lite-05",
			"moq-lite-06",
			"moq-lite-07",
			"moq-transport-18",
			"moq-transport-20",
			"moq-transport-22",
			"moq-transport-23"
		)
	)]
	pub version: Vec<moq_net::Version>,

	/// Offer the `ietf` extension on moq-lite-07 for moq-relay's own links via the private `_relay` feature.
	#[cfg(feature = "_relay")]
	#[usage(skip)]
	#[serde(skip)]
	pub ietf: bool,

	/// Decline MoQ Solicit, acting as a moq-transport peer without it. Behind the
	/// `test-support` feature: a test's door, not a setting.
	#[cfg(feature = "test-support")]
	#[usage(skip)]
	#[serde(skip)]
	pub decline_solicit: bool,

	/// The implementation to advertise in SETUP, as space-separated `name/version`
	/// product tokens. `None` advertises [`moq_net::IMPLEMENTATION`]; empty advertises
	/// nothing. Set by the embedding binary, not configured.
	#[usage(skip)]
	#[serde(skip)]
	pub implementation: Option<String>,

	/// TLS trust and client-certificate settings (`--connect-tls-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub tls: crate::tls::Connect,

	/// The released reconnect key, parsed only to explain its removal.
	///
	/// Native callers set [`crate::Client::with_reconnect`] on each client clone.
	/// TOML-only: the `--client-reconnect` flag lives on [`Legacy`] with the rest.
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) reconnect: Option<bool>,

	/// Retry pacing for [`crate::Client::connect`] (`--connect-backoff-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub backoff: Backoff,

	/// How [`crate::Client::connect`] reacts to a peer's GOAWAY (`--connect-goaway-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub goaway: Handover,

	/// WebSocket fallback settings (`--websocket-*`), used when QUIC is
	/// blocked.
	#[usage(flatten)]
	#[serde(default)]
	pub websocket: crate::websocket::Config,

	/// The released `--client-*` spellings and their env vars, kept parsing but
	/// hidden. Never read as settings: [`Config::deprecated`] names what replaced
	/// each one so a process can say so and stop.
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,

	/// The released `[client.quic]` table, which is now the shared top-level
	/// `[quic]`. See [`crate::listen::Config::quic`].
	///
	/// Parsed only so [`deprecated`](Self::deprecated) can name the replacement.
	#[usage(skip)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) quic: Option<crate::quic::Config>,
}

impl Config {
	/// Every released spelling this config was parsed from, across this section and
	/// the TLS and WebSocket ones it owns, each paired with what replaced it.
	///
	/// A binary checks this before anything else and exits when it isn't empty. The
	/// old spellings are parsed so the process can name their replacement, not so it
	/// can honor them: [`crate::client::Config::init`] rejects them too, so a config that
	/// skipped the check can't reach a dial that quietly ignored half of it.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = self.legacy.deprecated();
		found.extend(self.backoff.deprecated());
		found.extend(self.goaway.deprecated());
		if self.failover_delay.is_some() {
			found.toml("failover_delay", "race", None);
		}
		if self.reconnect.is_some() {
			found.toml(
				"reconnect",
				"Client::with_reconnect(bool)",
				Some("native API only; CLI clients always reconnect"),
			);
		}
		if self.quic.is_some() {
			found.toml("[client.quic]", "[quic]", Some("now applies to both directions"));
		}
		found.extend(self.tls.deprecated());
		found.extend(self.websocket.deprecated());
		found
	}

	/// Build the [`crate::Client`] this config describes.
	pub fn init(self, quic: crate::quic::Config) -> crate::Result<crate::Client> {
		crate::client::Config {
			connect: self,
			quic,
			..Default::default()
		}
		.init()
	}

	/// Returns the configured versions, defaulting to all if none specified.
	pub fn versions(&self) -> moq_net::Versions {
		if self.version.is_empty() {
			moq_net::Versions::default()
		} else {
			moq_net::Versions::from(self.version.clone())
		}
	}

	/// The dial knobs with defaults applied, ready to hand to a backend.
	///
	/// Every backend reads them from here so the four dial paths can't drift apart:
	/// the fields on this config are the overrides, and `Config::default().resolve()`
	/// is the defaults themselves.
	pub fn resolve(&self) -> Resolved {
		Resolved {
			bind: self.bind.unwrap_or_else(default_bind),
			race: self.race.map(Into::into).unwrap_or(DEFAULT_RACE),
			resolution_delay: self
				.resolution_delay
				.map(Into::into)
				.unwrap_or(DEFAULT_RESOLUTION_DELAY),
			timeout: self.timeout.map_or(Some(DEFAULT_TIMEOUT), Into::into),
		}
	}
}

/// The dial knobs with defaults filled in, produced by [`Config::resolve`].
///
/// Non-exhaustive because it gains a field for every knob [`Config`] gains, so build
/// it from [`Config::resolve`] rather than a struct literal.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Resolved {
	/// The requested local address, before accounting for an IPv4-only host.
	pub bind: net::SocketAddr,
	/// The Happy Eyeballs stagger between address attempts.
	pub race: std::time::Duration,
	/// How long the IPv4-only lookup waits for the full DNS answer.
	pub resolution_delay: std::time::Duration,
	/// The deadline one connection attempt gets, dial and handshake together, or `None` for none.
	pub timeout: Option<std::time::Duration>,
}

/// Which peer to dial: its URL and the credentials to present to it.
///
/// Derives [`usage_rs::Args`] for `--connect` and `--connect-token`; the dial
/// template those flags combine with is [`Config`], and [`Peer`] holds both.
#[serde_with::serde_as]
#[derive(Clone, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Target {
	/// The URL to dial.
	///
	/// Supports WebTransport (`https`/`http`), WebSocket (`ws`/`wss`), raw QUIC
	/// (`moqt`/`moql`), and QMux over `tcp`, `tls`, or `unix`. The URL path is the
	/// request/auth path (e.g. `/anon` for a public relay) and `?jwt=` supplies a
	/// token. `http://` first fetches `/certificate.sha256` for the (insecure)
	/// self-signed fingerprint; `https://` connects directly. With a client
	/// certificate set, dialing `http`, `ws`, `tcp`, or `unix` fails: none can present it.
	// `DisplayFromStr` keeps a malformed URL out of the config file's error, which url's
	// own `Deserialize` would quote whole.
	#[serde_as(as = "Option<serde_with::DisplayFromStr>")]
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(name = "connect", long = "connect", env = "MOQ_CONNECT", setting = "connect.url")]
	pub url: Option<Url>,

	/// Credentials to present on every dial, kept apart from the URL.
	///
	/// The first is the connection credential: it rides SETUP, and the URL query too
	/// while an offered version can't carry it in SETUP (lite before 07). Each other
	/// token rides its own AUTH stream, widening the session's grant. A URL that
	/// already has a `?jwt=` keeps it as the connection credential, and then every
	/// token rides AUTH. Replace a connection's through `Connection::tokens`.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[usage(
		name = "connect-token",
		long = "connect-token",
		env = "MOQ_CONNECT_TOKEN",
		setting = "connect.tokens"
	)]
	pub tokens: Vec<moq_net::auth::Token>,

	/// The released `connect` key, kept so [`deprecated`](Self::deprecated) can name [`url`](Self::url).
	#[serde_as(as = "Option<serde_with::DisplayFromStr>")]
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) connect: Option<Url>,
}

/// Show only the endpoint and redacted tokens when binaries trace their parsed config.
impl std::fmt::Debug for Target {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let endpoint = |url: &Option<Url>| url.as_ref().map(|url| format!("{}", Endpoint(url)));
		f.debug_struct("Target")
			.field("url", &endpoint(&self.url))
			.field("tokens", &self.tokens)
			.field("connect", &endpoint(&self.connect))
			.finish()
	}
}

impl Target {
	/// Every released spelling this target was parsed from, each paired with what replaced it.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = crate::cli::Deprecated::default();
		if self.connect.is_some() {
			found.toml("connect", "url", None);
		}
		found
	}
}

/// One peer to dial and how: the `[connect]` section of a binary that dials a single peer.
///
/// Flattens a [`Target`] and the [`Config`] template into one section, so a file
/// writes `url`, `tokens`, and the dial knobs side by side. A key neither one knows
/// is refused, as each refuses on its own.
#[derive(Clone, Debug, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(try_from = "PeerFile")]
#[non_exhaustive]
pub struct Peer {
	/// Which peer to dial (`--connect`, `--connect-token`).
	#[usage(flatten)]
	#[serde(flatten)]
	pub target: Target,

	/// How to dial it (`--connect-*`).
	#[usage(flatten)]
	#[serde(flatten)]
	pub config: Config,
}

/// What a [`Peer`] section deserializes through: `deny_unknown_fields` cannot see past
/// `flatten`, so the keys neither half took land in `unknown` and are refused here.
#[derive(serde::Deserialize)]
struct PeerFile {
	#[serde(flatten)]
	target: Target,
	#[serde(flatten)]
	config: Config,
	#[serde(flatten)]
	unknown: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
}

impl TryFrom<PeerFile> for Peer {
	type Error = String;

	fn try_from(file: PeerFile) -> Result<Self, Self::Error> {
		if let Some(key) = file.unknown.keys().next() {
			return Err(format!("unknown field `{key}`"));
		}
		Ok(Self {
			target: file.target,
			config: file.config,
		})
	}
}

impl Peer {
	/// Every released spelling this section was parsed from, each paired with what replaced it.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = self.target.deprecated();
		found.extend(self.config.deprecated());
		found
	}

	/// Build a [`crate::Client`] from the template whose connections start presenting the
	/// target's tokens. Pass [`Target::url`] to [`Client::connect`](crate::Client::connect).
	pub fn init(self, quic: crate::quic::Config) -> crate::Result<crate::Client> {
		let deprecated = self.target.deprecated();
		if !deprecated.is_empty() {
			return Err(crate::Error::Deprecated(deprecated));
		}
		let client = self.config.init(quic)?;
		Ok(client.with_credentials(self.target.tokens))
	}
}

#[cfg(test)]
mod addr_tests {
	use super::*;

	#[test]
	fn fixed_addresses_require_a_supported_nonempty_target() {
		let peer: net::SocketAddr = "127.0.0.1:443".parse().unwrap();
		for scheme in ["http", "ws", "tcp", "unix"] {
			let url = format!("{scheme}://relay.example/path").parse().unwrap();
			assert_eq!(Addr::pinned(url, [peer]), Err(Error::UnsupportedScheme(scheme.into())));
		}
		let url = Url::parse("https://relay.example/path?jwt=secret").unwrap();
		assert_eq!(Addr::pinned(url.clone(), []), Err(Error::EmptyAddresses));
		assert_eq!(
			Addr::pinned(Url::parse("moqt:/path").unwrap(), [peer]),
			Err(Error::MissingHost)
		);
		let target = Addr::pinned(url.clone(), [peer]).unwrap();
		assert_eq!(target.url(), &url);
		assert_eq!(target.addresses(), Some([peer].as_slice()));
		assert_eq!(Addr::new(url).addresses(), None);
	}
}

#[cfg(test)]
mod duration_tests {
	use super::*;
	crate::cli::duration::test_config_duration!(
		race_set_in_code_beats_parser_default,
		Config,
		race,
		"--connect-race",
		|c: &Config| c.resolve().race,
		|d| d
	);
	crate::cli::duration::test_config_duration!(
		resolution_delay_set_in_code_beats_parser_default,
		Config,
		resolution_delay,
		"--connect-resolution-delay",
		|c: &Config| c.resolve().resolution_delay,
		|d| d
	);
	crate::cli::duration::test_config_duration!(
		timeout_set_in_code_beats_parser_default,
		Config,
		timeout,
		"--connect-timeout",
		|c: &Config| c.resolve().timeout,
		Some
	);
}
