//! The accept side of an endpoint: what to listen on and how to be trusted.
//!
//! [`Config`] describes the listeners (QUIC, plus optional `tcp`/`unix` qmux)
//! and the served TLS identity. [`Routing`] is apart from it: what a server sharing its
//! address needs to keep each client's packets. The dial side lives in [`crate::connect`].

mod routing;

pub use routing::{Forward, LoadBalancer, Routing};

/// A QUIC listen address.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Bind {
	/// A resolved socket address.
	Addr(std::net::SocketAddr),
	/// A host and port to resolve when the listener binds.
	Host(String, u16),
}

impl Bind {
	/// The socket address this names, resolving a host now to its first address,
	/// since the listener binds one UDP socket.
	pub fn resolve(&self) -> std::io::Result<std::net::SocketAddr> {
		use std::net::ToSocketAddrs;
		match self {
			Self::Addr(addr) => Ok(*addr),
			// The formatted form, so a bracketed IPv6 host an embedder builds by hand
			// (`[::1]`) parses as an address.
			Self::Host(host, port) => format!("{host}:{port}")
				.to_socket_addrs()?
				.next()
				.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses resolved")),
		}
	}
}

impl std::str::FromStr for Bind {
	type Err = std::net::AddrParseError;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		let socket_error = match value.parse() {
			Ok(addr) => return Ok(Self::Addr(addr)),
			Err(err) => err,
		};

		let Some((host, port)) = value.rsplit_once(':') else {
			return Err(socket_error);
		};
		if host.is_empty() || host.contains(':') {
			return Err(socket_error);
		}
		let Ok(port) = port.parse() else {
			return Err(socket_error);
		};
		Ok(Self::Host(host.to_owned(), port))
	}
}

impl std::fmt::Display for Bind {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Addr(addr) => addr.fmt(f),
			Self::Host(host, port) => write!(f, "{host}:{port}"),
		}
	}
}

impl serde::Serialize for Bind {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: serde::Serializer,
	{
		serializer.collect_str(self)
	}
}

impl<'de> serde::Deserialize<'de> for Bind {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		String::deserialize(deserializer)?
			.parse()
			.map_err(serde::de::Error::custom)
	}
}

/// How long an accepted connection has to finish its handshake, unless overridden by `--listen-timeout`.
pub(crate) const DEFAULT_TIMEOUT: std::time::Duration = moq_net::server::DEFAULT_TIMEOUT;

/// The accept side of an endpoint: what to listen on and how to be trusted.
///
/// Derives [`usage_rs::Args`], so flatten it into a binary's own parser with
/// `#[usage(flatten)]`. The dial side is [`crate::connect::Config`].
#[derive(usage_rs::Args, Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Listen for QUIC (UDP) on the given address. Defaults to `[::]:443`.
	///
	/// Text configuration accepts socket addresses and `host:port` names. Hostnames
	/// are resolved when the listener binds (first address only). Leave unset while a
	/// `tcp`/`unix` listener is configured to run a stream-only server with no
	/// QUIC.
	#[usage(name = "listen", long = "listen", env = "MOQ_LISTEN", setting = "listen.bind")]
	pub bind: Option<Bind>,

	/// The released `listen` key, kept so [`deprecated`](Self::deprecated) can name [`bind`](Self::bind).
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) listen: Option<String>,

	/// QMux TCP listener (`--listen-tcp-bind`). When unset, TLS follows a configured
	/// server identity. Set `listen.tcp.tls = false` for plaintext explicitly.
	#[usage(flatten)]
	#[serde(default)]
	pub tcp: crate::tcp::Config,

	/// Plaintext qmux Unix-socket listener (`--listen-unix-bind`) with an optional
	/// peer-credential allowlist. Unix-only.
	#[cfg(unix)]
	#[usage(flatten)]
	#[serde(default)]
	pub unix: crate::unix::Config,

	/// Restrict the server to specific MoQ protocol version(s).
	///
	/// By default, the server accepts every supported version except the partial
	/// `moq-transport-23`.
	/// Use this to restrict to specific versions, e.g. `--listen-version moq-lite-02`.
	/// Can be specified multiple times to accept a subset of versions.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[usage(
		name = "listen-version",
		delimiter = ',',
		long = "listen-version",
		env = "MOQ_LISTEN_VERSION",
		setting = "listen.version",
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

	/// Builds the generator for the connection IDs each QUIC endpoint issues, in place of the
	/// default (shard-steered on a worker group, else keyed by the reset secret). Set by the
	/// embedding binary, not configured; refused with [`Routing::lb`]'s `id`, which encodes its
	/// own IDs.
	#[usage(skip)]
	#[serde(skip)]
	pub cids: Option<crate::quic::Cids>,

	/// Maximum time for one accepted connection to finish its handshake: the
	/// QUIC, WebTransport, WebSocket, or qmux one, then the MoQ SETUP, whatever the
	/// server runs under (admission, say), until the session is accepted. Defaults to
	/// 30 seconds; `none` waits forever, and zero is refused.
	///
	/// A peer that connects and then never speaks would otherwise hold its
	/// connection open indefinitely, since keep-alives count as activity. The
	/// connection is closed with a timeout code once this passes.
	#[usage(
		name = "listen-timeout",
		long = "listen-timeout",
		env = "MOQ_LISTEN_TIMEOUT",
		setting = "listen.timeout"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout: Option<crate::cli::Bound>,

	/// The certificates to serve and the roots that authenticate mTLS clients
	/// (`--listen-tls-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub tls: crate::tls::cli::Listen,

	/// QUIC stateless resets (`--listen-reset-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub reset: Reset,

	/// The released `--server-*` spellings and their env vars, kept parsing but hidden.
	/// Never read as settings: [`Config::deprecated`] names what replaced each one so a
	/// process can say so and stop.
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,

	/// The released `[server.quic]` table, which is now the shared top-level
	/// `[quic]`.
	///
	/// Parsed only so [`deprecated`](Self::deprecated) can name the replacement;
	/// `deny_unknown_fields` would otherwise refuse the file with nothing to
	/// migrate to.
	#[usage(skip)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) quic: Option<crate::quic::Config>,
}

/// QUIC stateless reset settings (`[listen.reset]`, `--listen-reset-*`).
#[derive(usage_rs::Args, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Reset {
	/// A file holding the secret the stateless reset key is derived from, as 64
	/// hexadecimal characters (`openssl rand -hex 32`).
	///
	/// A server restarted with the same secret resets its predecessor's connections,
	/// so peers reconnect at once instead of waiting out their idle timeout. Every
	/// holder can reset every other holder's connections, so share it between live
	/// servers only behind one address that routes by connection ID, as QUIC-LB or a
	/// handoff's reuseport group does.
	/// Unset draws a random key per process.
	#[usage(
		name = "listen-reset-secret",
		long = "listen-reset-secret",
		env = "MOQ_LISTEN_RESET_SECRET",
		setting = "listen.reset.secret"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub secret: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for Reset {
	/// Redact an inline key: the relay traces its whole resolved config.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let mut s = f.debug_struct("Reset");
		s.field("secret", &self.secret.as_deref().map(crate::secret::Redacted));
		s.finish()
	}
}

/// The QUIC listener settings with defaults applied, produced by [`Config::resolve`].
///
/// Non-exhaustive because it gains a field for every knob [`Config`] gains: a QUIC
/// runtime outside this crate must honor or refuse each one it reads.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Resolved {
	/// The QUIC listen address; unset leaves the choice of default to the runtime.
	pub bind: Option<Bind>,
	/// The versions to accept, every one when none was configured.
	pub versions: moq_net::Versions,
	/// The handshake deadline, from [`Config::resolved_timeout`].
	pub timeout: Option<std::time::Duration>,
	/// The served identity and the roots that authenticate mTLS clients.
	pub tls: crate::tls::Listen,
	/// The embedder's connection ID generators, from [`Config::cids`].
	pub cids: Option<crate::quic::Cids>,
	/// The file the stateless reset key is derived from.
	pub reset_secret: Option<std::path::PathBuf>,
}

/// One server's socket in a complete `SO_REUSEPORT` group.
///
/// Crate-private on purpose: [`crate::worker::Workers`] is the only thing that
/// forms a group here, and callers do not need its raw serving handles.
pub(crate) use kuic_sock::shard::Socket;

/// The released `--server-*` flags from before the accept side was named `listen`.
///
/// They carry their original env vars, which is why these are separate args rather
/// than Usage aliases: an alias renames the flag but not the variable, and a relay
/// deployed through the environment is the common case.
#[derive(Clone, PartialEq, Debug, Default, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(name = "server-bind", long = "server-bind", env = "MOQ_SERVER_BIND", hide = true)]
	bind: Option<String>,

	#[usage(
		name = "server-version",
		long = "server-version",
		env = "MOQ_SERVER_VERSION",
		hide = true
	)]
	version: Vec<moq_net::Version>,
}

impl Legacy {
	/// The released spellings in use, each paired with what replaced it.
	fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = crate::cli::Deprecated::default();
		if self.bind.is_some() {
			found.flag("--server-bind", Some("MOQ_SERVER_BIND"), "--listen / MOQ_LISTEN");
		}
		if !self.version.is_empty() {
			found.flag(
				"--server-version",
				Some("MOQ_SERVER_VERSION"),
				"--listen-version / MOQ_LISTEN_VERSION",
			);
		}
		found
	}
}

impl Config {
	/// Every released spelling this config was parsed from, across this section and
	/// the TLS, TCP, and Unix ones it owns, each paired with what replaced it.
	///
	/// A binary checks this before anything else and exits when it isn't empty. The
	/// old spellings are parsed so the process can name their replacement, not so it
	/// can honor them: [`crate::server::Config::init`] rejects them too, so a config that
	/// skipped the check can't reach a listener that quietly ignored half of it.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let mut found = self.legacy.deprecated();
		if self.listen.is_some() {
			found.toml("listen", "bind", None);
		}
		if self.quic.is_some() {
			found.toml("[server.quic]", "[quic]", Some("now applies to both directions"));
		}
		found.extend(self.tls.deprecated());
		found.extend(self.tcp.deprecated());
		#[cfg(unix)]
		found.extend(self.unix.deprecated());
		found
	}

	pub(crate) fn validate(&self) -> crate::Result<()> {
		self.resolved_timeout()?;
		if self.tcp.tls == Some(true) && self.tcp.bind.is_none() {
			return Err(crate::Error::NoBackend("--listen-tcp-tls requires --listen-tcp-bind"));
		}
		#[cfg(unix)]
		if !self.unix.allow.is_empty() && self.unix.bind.is_none() {
			return Err(crate::Error::NoBackend(
				"--listen-unix-allow-* requires --listen-unix-bind",
			));
		}
		Ok(())
	}

	/// Refuse what only the QUIC listener reads, for a server that has none.
	pub(crate) fn validate_stream_only(&self) -> crate::Result<()> {
		let tcp_tls = self.tcp.tls == Some(true);
		let tcp_plaintext = self.tcp.bind.is_some() && self.tcp.tls == Some(false);

		let refused = [
			(
				!tcp_tls && !tcp_plaintext && !self.tls.cert.is_empty(),
				"--listen-tls-cert needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && !tcp_plaintext && !self.tls.key.is_empty(),
				"--listen-tls-key needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && !tcp_plaintext && !self.tls.generate.is_empty(),
				"--listen-tls-generate needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(self.cids.is_some(), "listen.cids needs a QUIC listener (--listen)"),
			(
				self.reset.secret.is_some(),
				"--listen-reset-secret needs a QUIC listener (--listen)",
			),
		];
		match refused.into_iter().find(|(set, _)| *set) {
			Some((_, reason)) => Err(crate::Error::NoBackend(reason)),
			None => Ok(()),
		}
	}

	/// How long an accepted connection has to finish its handshake, or `None` to wait
	/// forever: for `none`, and for a timeout too long for the clock to reach.
	///
	/// Refuses a zero timeout, which once meant `none`.
	pub fn resolved_timeout(&self) -> crate::Result<Option<std::time::Duration>> {
		let timeout: Option<std::time::Duration> = self.timeout.map_or(Some(DEFAULT_TIMEOUT), Into::into);
		if timeout.is_some_and(|timeout| timeout.is_zero()) {
			return Err(crate::Error::ZeroBound("listen.timeout"));
		}
		Ok(timeout.filter(|&timeout| kio::clock::now().checked_add(timeout).is_some()))
	}

	/// The QUIC listener settings, for a runtime outside this crate to map.
	///
	/// Refuses released spellings and invalid combinations, as [`crate::server::Config::init`]
	/// does. Destructures every field, so a new one fails to compile here until it is
	/// either carried into [`Resolved`] or named as something a QUIC listener never
	/// reads.
	pub fn resolve(&self) -> crate::Result<Resolved> {
		let deprecated = self.deprecated();
		if !deprecated.is_empty() {
			return Err(crate::Error::Deprecated(deprecated));
		}
		self.validate()?;

		let Self {
			bind,
			version: _,
			timeout: _,
			tls,
			cids,
			reset: Reset { secret: reset_secret },
			// Served by `Server` on the caller's runtime, never by a QUIC listener.
			tcp: _,
			#[cfg(unix)]
				unix: _,
			// Refused above as deprecated.
			listen: _,
			legacy: _,
			quic: _,
		} = self;

		Ok(Resolved {
			bind: bind.clone(),
			versions: self.versions(),
			timeout: self.resolved_timeout()?,
			tls: tls.clone().try_into()?,
			cids: cids.clone(),
			reset_secret: reset_secret.clone(),
		})
	}
}

#[cfg(test)]
mod tests {
	/// The relay traces its whole config, so an inline key never reaches a `Debug`.
	#[test]
	fn debug_redacts_an_inline_secret() {
		let key = "00".repeat(32);
		let reset = Reset {
			secret: Some(key.clone().into()),
			..Default::default()
		};
		assert!(!format!("{reset:?}").contains(&key));
	}

	use super::*;

	/// `none` turns the handshake deadline off; a zero one, which used to, is refused.
	#[test]
	fn a_zero_timeout_is_refused() {
		let mut config = Config {
			timeout: Some(std::time::Duration::ZERO.into()),
			..Default::default()
		};
		assert!(matches!(
			config.validate(),
			Err(crate::Error::ZeroBound("listen.timeout"))
		));
		// Embedders that map the config themselves, skipping validation, are refused too.
		assert!(matches!(
			config.server(),
			Err(crate::Error::ZeroBound("listen.timeout"))
		));
		config.timeout = Some(crate::cli::Bound::NONE);
		assert_eq!(config.resolved_timeout().unwrap(), None);
		assert!(config.validate().is_ok());
	}

	/// The SETUP extensions are no setting: a file naming them is refused.
	#[test]
	fn extensions_are_not_a_setting() {
		assert!(toml::from_str::<Config>("[extensions]\nsolicit = false\n").is_err());
	}
	/// A parser wrapping the config, since it derives `Args` (see the note in
	/// [`crate::connect`]).
	#[derive(usage_rs::Cli)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(settings)]
	struct Cli {
		#[usage(flatten)]
		config: Config,
	}

	fn config_from<I, T>(args: I) -> Config
	where
		I: IntoIterator<Item = T>,
		T: Into<std::ffi::OsString> + Clone,
	{
		let args = args.into_iter().map(Into::into).collect::<Vec<std::ffi::OsString>>();
		let args = args
			.iter()
			.skip(1)
			.map(std::ffi::OsString::as_os_str)
			.collect::<Vec<_>>();
		Cli::parse_from(&args).unwrap().config
	}

	/// Every released `--server-*` spelling keeps parsing,
	/// so the process can name its replacement rather than leave Usage reporting an
	/// unexpected argument. None of them configure anything.
	#[test]
	fn released_server_spellings_are_reported_not_applied() {
		let config = config_from([
			"test",
			"--server-bind",
			"[::]:4443",
			"--server-version",
			"moq-lite-03",
			"--server-tls-cert",
			"/tmp/cert.pem",
			"--server-tls-root",
			"/tmp/ca.pem",
		]);
		assert_eq!(config.bind, None);
		assert!(config.version.is_empty());
		assert!(config.tls.cert.is_empty());
		assert!(config.tls.root.is_empty());

		let reported = config.deprecated().to_string();
		for line in [
			"--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN",
			"--server-version / MOQ_SERVER_VERSION -> --listen-version / MOQ_LISTEN_VERSION",
			"--tls-cert / MOQ_SERVER_TLS_CERT -> --listen-tls-cert / MOQ_LISTEN_TLS_CERT",
			"--server-tls-root / MOQ_SERVER_TLS_ROOT -> --listen-tls-root / MOQ_LISTEN_TLS_ROOT",
		] {
			assert!(reported.contains(line), "missing {line:?} from {reported}");
		}
	}

	/// A `--listen` next to the spelling it replaced is still refused: honoring one
	/// half of a command line and refusing the other is how a deployment ends up
	/// running on settings nobody wrote.
	#[test]
	fn a_canonical_spelling_does_not_excuse_a_released_one() {
		let config = config_from(["test", "--listen", "[::]:443", "--server-bind", "[::]:4443"]);
		assert_eq!(
			config.bind.as_ref().map(ToString::to_string).as_deref(),
			Some("[::]:443")
		);
		assert!(config.deprecated().to_string().contains("--server-bind"));

		let config = config_from(["test", "--listen", "[::]:443"]);
		assert!(config.deprecated().is_empty());
	}

	/// The released TOML key still parses so the process can name `bind`, but it
	/// configures nothing.
	#[test]
	fn released_listen_key_is_reported_not_applied() {
		let config: Config = toml::from_str(r#"listen = "[::]:443""#).expect("parse");
		assert_eq!(config.bind, None);
		assert!(
			config.deprecated().to_string().contains("listen -> bind"),
			"{}",
			config.deprecated()
		);
	}

	#[test]
	fn bind_host_round_trips_as_text() {
		#[derive(serde::Serialize, serde::Deserialize)]
		struct Wrapper {
			bind: Bind,
		}

		let expected = Bind::Host("relay.example.com".to_string(), 443);
		let encoded = toml::to_string(&Wrapper { bind: expected.clone() }).expect("serialize");
		let decoded: Wrapper = toml::from_str(&encoded).expect("deserialize");
		assert_eq!(decoded.bind, expected);

		assert!("relay.example.com:443:8443".parse::<Bind>().is_err());
	}

	#[test]
	fn bind_host_resolves_dns() {
		let addr = Bind::Host("localhost".to_string(), 0).resolve().unwrap();
		assert!(addr.ip().is_loopback());
		assert_eq!(addr.port(), 0);
	}

	fn random_cids() -> crate::quic::Cids {
		let generator = std::sync::Arc::new(crate::quic::RandomConnectionIdGenerator::default());
		crate::quic::Cids::new(move |_, _| generator.clone())
	}

	/// One source owns connection IDs: an embedder's generator beside a QUIC-LB server ID is
	/// refused rather than either silently winning.
	#[tokio::test]
	async fn cids_with_a_quic_lb_id_refuses_to_start() {
		let with_cids = |cids| {
			let mut config = crate::server::Config::default();
			config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
			config.listen.tls.generate = vec!["localhost".into()];
			config.listen.cids = cids;
			config.routing.lb.id = Some("ab".parse().unwrap());
			config.init()
		};
		with_cids(None).expect("QUIC-LB alone");
		match with_cids(Some(random_cids())) {
			Err(crate::Error::NoBackend(reason)) => {
				assert!(reason.contains("listen.cids cannot be combined"), "{reason}")
			}
			Err(err) => panic!("{err}"),
			Ok(_) => panic!("listen.cids was combined with a QUIC-LB server ID"),
		}
	}

	/// A stream-only server opens no QUIC listener even with a bind configured,
	/// which is what lets a worker group hold that address instead.
	#[tokio::test]
	async fn init_streams_leaves_quic_alone() {
		let config = Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			..Default::default()
		};

		let server = config.init_streams().unwrap();
		assert!(server.local_addr().is_none());
	}

	/// A stream-only server refuses a setting only QUIC reads rather than
	/// ignoring it, and accepts it once QUIC lives elsewhere.
	#[tokio::test]
	async fn stream_only_refuses_quic_settings() {
		let stream_only = || Config {
			tcp: crate::tcp::Config {
				bind: Some("127.0.0.1:0".parse().unwrap()),
				..Default::default()
			},
			..Default::default()
		};
		type Set = fn(&mut Config);
		let cases: [(&str, Set); 2] = [
			("--listen-reset-secret", |c| c.reset.secret = Some("reset.key".into())),
			("listen.cids", |c| c.cids = Some(random_cids())),
		];
		for (name, set) in cases {
			let mut config = stream_only();
			set(&mut config);
			match config.clone().init(Default::default()) {
				Err(crate::Error::NoBackend(reason)) => assert!(reason.starts_with(name), "{name}: {reason}"),
				Err(err) => panic!("{name}: {err}"),
				Ok(_) => panic!("{name} was ignored"),
			}
			config.init_streams().expect("streams beside worker-owned QUIC");
		}

		// An unset flag defaults to `tls://` when the listener has an identity.
		let mut config = stream_only();
		config.tls.generate = vec!["localhost".into()];
		config
			.clone()
			.init(Default::default())
			.expect("TLS defaults on for a stream listener");

		// An explicit false keeps the same listener plaintext.
		config.tcp.tls = Some(false);
		config.init(Default::default()).expect("explicit plaintext opt-out");
	}

	/// A Unix allowlist without the Unix listener it gates is refused.
	#[cfg(unix)]
	#[test]
	fn unix_allow_requires_unix_bind() {
		let mut config = Config::default();
		config.unix.allow.uid = vec![0];
		match config.init(Default::default()) {
			Err(crate::Error::NoBackend(reason)) => assert!(reason.contains("--listen-unix-bind"), "{reason}"),
			Err(err) => panic!("{err}"),
			Ok(_) => panic!("the allowlist was ignored"),
		}
	}

	/// The default constructor still binds QUIC when nothing else is configured,
	/// which is the behavior `init_streams` had to be a separate call to avoid
	/// changing.
	#[tokio::test]
	async fn init_still_defaults_to_quic() {
		let mut config = Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			..Default::default()
		};
		config.tls.generate = vec!["localhost".to_string()];

		let server = config.init(Default::default()).unwrap();
		assert!(server.local_addr().is_some());
	}

	/// The handshake deadline defaults on, from the parser and in code alike, and
	/// `none` turns it off.
	#[test]
	fn timeout_defaults_and_disables() {
		let secs = std::time::Duration::from_secs;
		assert_eq!(Config::default().resolved_timeout().unwrap(), Some(DEFAULT_TIMEOUT));
		assert_eq!(config_from(["test"]).resolved_timeout().unwrap(), Some(DEFAULT_TIMEOUT));
		assert_eq!(
			config_from(["test", "--listen-timeout", "3s"])
				.resolved_timeout()
				.unwrap(),
			Some(secs(3))
		);
		assert_eq!(
			config_from(["test", "--listen-timeout", "none"])
				.resolved_timeout()
				.unwrap(),
			None
		);

		let config: Config = toml::from_str(r#"timeout = "4s""#).expect("parse");
		assert_eq!(config.resolved_timeout().unwrap(), Some(secs(4)));

		// Past the clock's range is forever, not a panic on the first accept.
		let config = Config {
			timeout: Some((std::time::Duration::MAX).into()),
			..Default::default()
		};
		assert_eq!(config.resolved_timeout().unwrap(), None);
	}
}

#[cfg(test)]
mod duration_tests {
	use super::*;
	crate::cli::duration::test_config_duration!(
		timeout_set_in_code_beats_parser_default,
		Config,
		timeout,
		"--listen-timeout",
		// A zero, which once meant no deadline, is refused.
		|c: &Config| c.resolved_timeout().map_err(|_| ()),
		|value: std::time::Duration| if value.is_zero() { Err(()) } else { Ok(Some(value)) }
	);
}
