//! The accept side of an endpoint: what to listen on and how to be trusted.
//!
//! [`Config`] describes the listeners (QUIC, plus optional `tcp`/`unix` qmux)
//! and the served TLS identity. The dial side lives in [`crate::connect`].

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
#[derive(usage_rs::Args, Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Declarative admission policy applied before a QUIC TLS handshake, for `moq-relay`'s
	/// cluster listener via the private `_relay` feature.
	#[cfg(any(feature = "_relay", test))]
	#[usage(skip)]
	#[serde(skip)]
	pub pre_handshake: Option<PreHandshake>,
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

	/// QMux TCP listener (`--listen-tcp-bind`), plaintext unless `--listen-tcp-tls` is set.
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
	/// By default, the server accepts every supported version except the work-in-progress
	/// `moq-lite-08-wip` and the partial `moq-transport-23`.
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
			"moq-lite-08-wip",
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
	pub tls: crate::tls::Listen,

	/// IPv4 address advertised as the QUIC preferred_address.
	///
	/// Supporting clients (Chrome M131+) migrate to this address shortly after
	/// the handshake completes; kuic's own client stays on the first. Typical use: handshake on an
	/// anycast IP, steady-state on this host's unicast IP.
	///
	/// Honored by the QUIC backend. Accept-only, which is why it lives
	/// here rather than in the shared QUIC settings.
	#[usage(
		name = "listen-preferred-v4",
		long = "listen-preferred-v4",
		env = "MOQ_LISTEN_PREFERRED_V4",
		setting = "listen.preferred_v4"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub preferred_v4: Option<std::net::SocketAddrV4>,

	/// IPv6 address advertised as the QUIC preferred_address. Like `--listen-preferred-v4`, for IPv6.
	#[usage(
		name = "listen-preferred-v6",
		long = "listen-preferred-v6",
		env = "MOQ_LISTEN_PREFERRED_V6",
		setting = "listen.preferred_v6"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub preferred_v6: Option<std::net::SocketAddrV6>,

	/// QUIC-LB connection-ID encoding (`[listen.lb]`).
	#[usage(flatten)]
	#[serde(default)]
	pub lb: LoadBalancer,

	/// QUIC stateless resets (`--listen-reset-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub reset: Reset,

	/// The released `--server-*` and `--listen-quic-lb-*` spellings and their env
	/// vars, kept parsing but hidden. Never read as settings: [`Config::deprecated`]
	/// names what replaced each one so a process can say so and stop.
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

/// Bounds work that an untrusted QUIC source can hold before TLS completes.
///
/// Exposed via the private `_relay` feature for `moq-relay`'s cluster listener.
#[cfg(any(feature = "_relay", test))]
#[derive(Clone, Copy, Debug)]
pub struct PreHandshake {
	/// Maximum number of simultaneous pre-handshake connections from one source IPv4 address or
	/// IPv6 /64 prefix.
	pub max_per_source: std::num::NonZeroUsize,
}

/// QUIC stateless reset settings (`[listen.reset]`, `--listen-reset-*`).
#[derive(usage_rs::Args, Clone, Default, serde::Serialize, serde::Deserialize)]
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

	/// The role of this listener among those configured with the same secret, or `None`
	/// for the secret's own key.
	///
	/// Each label derives its own key, so a listener resets only the connections of
	/// listeners sharing both its secret and its label. Changing the label changes the
	/// key, as changing the secret does.
	#[usage(skip)]
	#[serde(skip)]
	pub label: Option<String>,
}

impl Reset {
	/// Read the secret for this listener's role, or `None` when no file is configured.
	///
	/// Without a [`label`](Self::label) this is the file's secret unchanged. With one it
	/// is derived from both with `provider`'s HKDF-SHA256.
	pub fn read(
		&self,
		provider: &crate::crypto::Provider,
	) -> Result<Option<crate::secret::Secret>, crate::secret::Error> {
		let Some(path) = &self.secret else {
			return Ok(None);
		};
		let secret = crate::secret::Secret::read(path)?;
		Ok(Some(match &self.label {
			Some(label) => secret.derive(provider, label)?,
			None => secret,
		}))
	}
}

impl std::fmt::Debug for Reset {
	/// Redact an inline key: the relay traces its whole resolved config.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Reset")
			.field("secret", &self.secret.as_deref().map(crate::secret::Redacted))
			.field("label", &self.label)
			.finish()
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
	/// The implementation to advertise in SETUP, or the runtime's own when unset.
	pub implementation: Option<String>,
	/// The handshake deadline, from [`Config::resolved_timeout`].
	pub timeout: Option<std::time::Duration>,
	/// The served identity and the roots that authenticate mTLS clients.
	pub tls: crate::tls::Listen,
	/// The IPv4 QUIC preferred_address to advertise.
	pub preferred_v4: Option<std::net::SocketAddrV4>,
	/// The IPv6 QUIC preferred_address to advertise.
	pub preferred_v6: Option<std::net::SocketAddrV6>,
	/// The QUIC-LB connection-ID encoding.
	pub lb: LoadBalancer,
	/// The secret and role the stateless reset key is derived from; see [`Reset::read`].
	pub reset: Reset,
	/// The file the stateless reset key is derived from.
	#[deprecated(note = "use `reset`, whose `label` also selects the key")]
	pub reset_secret: Option<std::path::PathBuf>,
}

/// One server's socket in a complete `SO_REUSEPORT` group.
///
/// Crate-private on purpose: [`crate::worker::Workers`] is the only thing that
/// forms a group here, and callers do not need its raw serving handles.
pub(crate) use kuic_sock::shard::Socket;

/// The released `--server-*` flags from before the accept side was named `listen`, and
/// the `--listen-quic-lb-*` ones from before they joined their `[listen.lb]` table.
///
/// They carry their original env vars, which is why these are separate args rather
/// than Usage aliases: an alias renames the flag but not the variable, and a relay
/// deployed through the environment is the common case.
#[derive(Clone, Debug, Default, usage_rs::Args)]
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

	#[usage(
		name = "server-preferred-v4",
		long = "server-preferred-v4",
		env = "MOQ_SERVER_PREFERRED_V4",
		hide = true
	)]
	preferred_v4: Option<std::net::SocketAddrV4>,

	#[usage(
		name = "server-preferred-v6",
		long = "server-preferred-v6",
		env = "MOQ_SERVER_PREFERRED_V6",
		hide = true
	)]
	preferred_v6: Option<std::net::SocketAddrV6>,

	#[usage(
		name = "server-quic-lb-id",
		long = "server-quic-lb-id",
		env = "MOQ_SERVER_QUIC_LB_ID",
		hide = true
	)]
	lb_id: Option<crate::quic::ServerId>,

	#[usage(
		name = "server-quic-lb-nonce",
		long = "server-quic-lb-nonce",
		env = "MOQ_SERVER_QUIC_LB_NONCE",
		hide = true
	)]
	lb_nonce: Option<usize>,

	#[usage(
		name = "listen-quic-lb-id",
		long = "listen-quic-lb-id",
		env = "MOQ_LISTEN_QUIC_LB_ID",
		hide = true
	)]
	quic_lb_id: Option<crate::quic::ServerId>,

	#[usage(
		name = "listen-quic-lb-nonce",
		long = "listen-quic-lb-nonce",
		env = "MOQ_LISTEN_QUIC_LB_NONCE",
		hide = true
	)]
	quic_lb_nonce: Option<usize>,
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
		if self.preferred_v4.is_some() {
			found.flag(
				"--server-preferred-v4",
				Some("MOQ_SERVER_PREFERRED_V4"),
				"--listen-preferred-v4 / MOQ_LISTEN_PREFERRED_V4",
			);
		}
		if self.preferred_v6.is_some() {
			found.flag(
				"--server-preferred-v6",
				Some("MOQ_SERVER_PREFERRED_V6"),
				"--listen-preferred-v6 / MOQ_LISTEN_PREFERRED_V6",
			);
		}
		if self.lb_id.is_some() {
			found.flag(
				"--server-quic-lb-id",
				Some("MOQ_SERVER_QUIC_LB_ID"),
				"--listen-lb-id / MOQ_LISTEN_LB_ID",
			);
		}
		if self.lb_nonce.is_some() {
			found.flag(
				"--server-quic-lb-nonce",
				Some("MOQ_SERVER_QUIC_LB_NONCE"),
				"--listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
			);
		}
		if self.quic_lb_id.is_some() {
			found.flag(
				"--listen-quic-lb-id",
				Some("MOQ_LISTEN_QUIC_LB_ID"),
				"--listen-lb-id / MOQ_LISTEN_LB_ID",
			);
		}
		if self.quic_lb_nonce.is_some() {
			found.flag(
				"--listen-quic-lb-nonce",
				Some("MOQ_LISTEN_QUIC_LB_NONCE"),
				"--listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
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
		if self.lb.nonce.is_some() && self.lb.id.is_none() {
			return Err(crate::Error::NoBackend("--listen-lb-nonce requires --listen-lb-id"));
		}
		let forward = &self.lb.forward;
		if forward.configured() {
			let refused = [
				(self.lb.id.is_none(), "--listen-lb-forward-* requires --listen-lb-id"),
				(
					forward.bind.is_none(),
					"--listen-lb-forward-* requires --listen-lb-forward-bind",
				),
				(
					forward.key.is_none(),
					"--listen-lb-forward-bind requires --listen-lb-forward-key",
				),
				(
					forward.peers.is_none(),
					"--listen-lb-forward-bind requires --listen-lb-forward-peers",
				),
				(
					forward.bind.is_some_and(|bind| bind.ip().is_unspecified()),
					"--listen-lb-forward-bind needs a specific IP, which its peers list",
				),
			];
			if let Some((_, reason)) = refused.into_iter().find(|(set, _)| *set) {
				return Err(crate::Error::NoBackend(reason));
			}
		}
		Ok(())
	}

	/// Refuse what only the QUIC listener reads, for a server that has none.
	pub(crate) fn validate_stream_only(&self) -> crate::Result<()> {
		let tcp_tls = self.tcp.tls == Some(true);
		let identity = self.tls.identity.is_some();

		let refused = [
			(
				!tcp_tls && !self.tls.cert.is_empty(),
				"--listen-tls-cert needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && !self.tls.key.is_empty(),
				"--listen-tls-key needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && !self.tls.generate.is_empty(),
				"--listen-tls-generate needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && identity,
				"tls.identity needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && self.tls.provider.is_some(),
				"tls.provider needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && self.tls.resolver.is_some(),
				"tls.resolver needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				!tcp_tls && self.tls.reload.is_some(),
				"tls.reload needs a TLS listener (--listen or --listen-tcp-tls)",
			),
			(
				self.preferred_v4.is_some(),
				"--listen-preferred-v4 needs a QUIC listener (--listen)",
			),
			(
				self.preferred_v6.is_some(),
				"--listen-preferred-v6 needs a QUIC listener (--listen)",
			),
			(self.lb.id.is_some(), "--listen-lb-id needs a QUIC listener (--listen)"),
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
			// Offered by the moq-net server every listener accepts with, which no QUIC
			// listener reads.
			#[cfg(feature = "_relay")]
				ietf: _,
			#[cfg(feature = "test-support")]
				decline_solicit: _,
			implementation,
			timeout: _,
			tls,
			preferred_v4,
			preferred_v6,
			lb,
			reset,
			// Served by `Server` on the caller's runtime, never by a QUIC listener.
			tcp: _,
			#[cfg(unix)]
				unix: _,
			// Refused above as deprecated.
			listen: _,
			legacy: _,
			quic: _,
			#[cfg(any(feature = "_relay", test))]
				pre_handshake: _,
		} = self;

		#[expect(deprecated, reason = "still filled in for runtimes that read `reset_secret`")]
		Ok(Resolved {
			bind: bind.clone(),
			versions: self.versions(),
			implementation: implementation.clone(),
			timeout: self.resolved_timeout()?,
			tls: tls.clone(),
			preferred_v4: *preferred_v4,
			preferred_v6: *preferred_v6,
			lb: lb.clone(),
			reset: reset.clone(),
			reset_secret: reset.secret.clone(),
		})
	}

	/// Return the effective QUIC-LB connection-ID encoding.
	pub(crate) fn load_balancer(&self) -> Option<crate::quic::LoadBalancer> {
		let forward = &self.lb.forward;
		self.lb.id.clone().map(|id| crate::quic::LoadBalancer {
			id,
			nonce: self.lb.nonce.unwrap_or(8),
			forward: match (forward.bind, &forward.key, &forward.peers) {
				(Some(bind), Some(key), Some(peers)) => Some(crate::quic::Forward {
					bind,
					key: key.clone(),
					peers: peers.clone(),
				}),
				_ => None,
			},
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
		let forward = Forward {
			key: Some(key.clone().into()),
			..Default::default()
		};
		assert!(!format!("{reset:?} {forward:?}").contains(&key));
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

	/// Every released `--server-*` and `--listen-quic-lb-*` spelling keeps parsing,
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
			"--server-preferred-v4",
			"192.0.2.1:443",
			"--server-quic-lb-id",
			"ab",
			"--server-quic-lb-nonce",
			"8",
			"--listen-quic-lb-id",
			"cd",
			"--listen-quic-lb-nonce",
			"9",
			"--server-tls-cert",
			"/tmp/cert.pem",
			"--server-tls-root",
			"/tmp/ca.pem",
		]);
		assert_eq!(config.bind, None);
		assert!(config.version.is_empty());
		assert_eq!(config.preferred_v4, None);
		assert!(config.lb.id.is_none());
		assert!(config.lb.nonce.is_none());
		assert!(config.tls.cert.is_empty());
		assert!(config.tls.root.is_empty());

		let reported = config.deprecated().to_string();
		for line in [
			"--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN",
			"--server-version / MOQ_SERVER_VERSION -> --listen-version / MOQ_LISTEN_VERSION",
			"--server-preferred-v4 / MOQ_SERVER_PREFERRED_V4 -> --listen-preferred-v4 / MOQ_LISTEN_PREFERRED_V4",
			"--server-quic-lb-id / MOQ_SERVER_QUIC_LB_ID -> --listen-lb-id / MOQ_LISTEN_LB_ID",
			"--server-quic-lb-nonce / MOQ_SERVER_QUIC_LB_NONCE -> --listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
			"--listen-quic-lb-id / MOQ_LISTEN_QUIC_LB_ID -> --listen-lb-id / MOQ_LISTEN_LB_ID",
			"--listen-quic-lb-nonce / MOQ_LISTEN_QUIC_LB_NONCE -> --listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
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

	#[test]
	fn cli_load_balancer_survives_the_merge_round_trip() {
		let config = config_from(["test", "--listen-lb-id", "ab", "--listen-lb-nonce", "9"]);
		let encoded = toml::Value::try_from(config).expect("serialize");
		let decoded: Config = encoded.try_into().expect("deserialize");
		assert_eq!(
			decoded.load_balancer(),
			Some(crate::quic::LoadBalancer {
				id: "ab".parse().unwrap(),
				nonce: 9,
				forward: None,
			})
		);
	}

	#[test]
	fn quic_lb_nonce_without_id_refuses_to_start() {
		let config: Config = toml::from_str("[lb]\nnonce = 8").unwrap();
		assert!(
			matches!(config.validate(), Err(crate::Error::NoBackend(reason)) if reason.contains("requires --listen-lb-id"))
		);
	}

	#[test]
	fn removed_load_balancer_paths_are_refused() {
		for body in [
			"lb_id = \"ab\"",
			"lb_nonce = 8",
			"__cli_lb_id = \"ab\"",
			"load_balancer = { id = \"ab\", nonce = 8 }",
		] {
			assert!(toml::from_str::<Config>(body).is_err(), "{body}");
		}
	}

	/// Programmatic configuration keeps the QUIC-LB id and nonce paired.
	#[test]
	fn load_balancer_is_a_single_typed_value() {
		assert_eq!(Config::default().load_balancer(), None);

		let config: Config = toml::from_str(
			r#"
[lb]
id = "ab"
nonce = 8

[lb.forward]
bind = "10.0.0.1:4443"
key = "forward.key"
peers = "peers.toml"
"#,
		)
		.unwrap();
		assert_eq!(
			config.load_balancer(),
			Some(crate::quic::LoadBalancer {
				id: "ab".parse().unwrap(),
				nonce: 8,
				forward: Some(crate::quic::Forward {
					bind: "10.0.0.1:4443".parse().unwrap(),
					key: "forward.key".into(),
					peers: "peers.toml".into(),
				}),
			})
		);
	}

	/// Forwarding needs a server ID and all three of its settings, and a bind its peers can name.
	#[test]
	fn quic_lb_forward_refuses_a_partial_config() {
		let complete = "[lb]\nid = \"ab\"\n[lb.forward]\nbind = \"10.0.0.1:4443\"\nkey = \"k\"\npeers = \"p\"\n";
		let config: Config = toml::from_str(complete).unwrap();
		config.validate().expect("complete");

		for (body, needle) in [
			(complete.replace("id = \"ab\"\n", ""), "requires --listen-lb-id"),
			(
				complete.replace("bind = \"10.0.0.1:4443\"\n", ""),
				"requires --listen-lb-forward-bind",
			),
			(
				complete.replace("key = \"k\"\n", ""),
				"requires --listen-lb-forward-key",
			),
			(
				complete.replace("peers = \"p\"\n", ""),
				"requires --listen-lb-forward-peers",
			),
			(complete.replace("10.0.0.1", "0.0.0.0"), "needs a specific IP"),
		] {
			let config: Config = toml::from_str(&body).unwrap();
			match config.validate() {
				Err(crate::Error::NoBackend(reason)) => assert!(reason.contains(needle), "{body}: {reason}"),
				other => panic!("{body}: {other:?}"),
			}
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

	/// A stream-only server refuses each setting only QUIC reads rather than
	/// ignoring it, and accepts them once QUIC lives elsewhere.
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
		let cases: [(&str, Set); 10] = [
			("tls.provider", |c| c.tls.provider = Some(crate::crypto::provider())),
			("--listen-tls-cert", |c| c.tls.cert = vec!["cert.pem".into()]),
			("--listen-tls-key", |c| c.tls.key = vec!["key.pem".into()]),
			("--listen-tls-generate", |c| c.tls.generate = vec!["localhost".into()]),
			("tls.reload", |c| {
				c.tls.reload = Some(crate::tls::ReloadTrigger::default())
			}),
			("tls.resolver", |c| {
				#[derive(Debug)]
				struct NoCert;
				impl rustls::server::ResolvesServerCert for NoCert {
					fn resolve(
						&self,
						_: rustls::server::ClientHello<'_>,
					) -> Option<std::sync::Arc<rustls::sign::CertifiedKey>> {
						None
					}
				}
				c.tls.resolver = Some(std::sync::Arc::new(NoCert));
			}),
			("--listen-preferred-v4", |c| {
				c.preferred_v4 = Some("192.0.2.1:443".parse().unwrap())
			}),
			("--listen-preferred-v6", |c| {
				c.preferred_v6 = Some("[2001:db8::1]:443".parse().unwrap())
			}),
			("--listen-lb-id", |c| c.lb.id = Some("ab".parse().unwrap())),
			("--listen-reset-secret", |c| c.reset.secret = Some("reset.key".into())),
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

		// `tls://` serves the certificate.
		let mut config = stream_only();
		config.tcp.tls = Some(true);
		config.tls.generate = vec!["localhost".into()];
		config.init(Default::default()).expect("a TLS stream listener");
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

/// QUIC-LB settings for a listener, unset until a server ID is supplied.
#[derive(Clone, Debug, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LoadBalancer {
	/// Server ID to embed in connection IDs for QUIC-LB compatibility.
	/// If set, connection IDs will be derived semi-deterministically.
	#[usage(
		name = "listen-lb-id",
		long = "listen-lb-id",
		env = "MOQ_LISTEN_LB_ID",
		setting = "listen.lb.id"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub id: Option<crate::quic::ServerId>,

	/// Number of random nonce bytes in QUIC-LB connection IDs.
	/// Must be at least 4, and server_id + nonce + 1 must not exceed 20.
	#[usage(
		name = "listen-lb-nonce",
		long = "listen-lb-nonce",
		env = "MOQ_LISTEN_LB_NONCE",
		setting = "listen.lb.nonce",
		requires = "--listen-lb-id"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub nonce: Option<usize>,

	/// Forwarding to the other servers behind this one's address (`[listen.lb.forward]`).
	#[usage(flatten)]
	#[serde(default)]
	pub forward: Forward,
}

/// QUIC-LB forwarding (`[listen.lb.forward]`, `--listen-lb-forward-*`).
///
/// Behind an anycast address or a load-balanced VIP, a route change or a rebalance can land an
/// established connection's packets on another server. With forwarding, that server hands each
/// packet whose connection ID names another server to the owner, which processes it as if the
/// client had sent it there and keeps replying from the shared address. Only packets after the
/// handshake are forwarded, so the front end must still keep a handshake on one server.
#[derive(Clone, Default, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Forward {
	/// The UDP address this server receives forwards on, and the one its peers name it by.
	/// Needs a specific IP, since a forward is accepted only from a peer's listed address.
	#[usage(
		name = "listen-lb-forward-bind",
		long = "listen-lb-forward-bind",
		env = "MOQ_LISTEN_LB_FORWARD_BIND",
		setting = "listen.lb.forward.bind"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bind: Option<std::net::SocketAddr>,

	/// A file holding the key every server forwarding to this one shares, as 64 hexadecimal
	/// characters (`openssl rand -hex 32`). It authenticates each forward, which carries a
	/// client address the receiver would otherwise take on trust.
	#[usage(
		name = "listen-lb-forward-key",
		long = "listen-lb-forward-key",
		env = "MOQ_LISTEN_LB_FORWARD_KEY",
		setting = "listen.lb.forward.key"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub key: Option<std::path::PathBuf>,

	/// A TOML file naming each server's forward address by its hex server ID, such as
	/// `"02" = "10.0.0.2:4443"`. Reloaded when it changes, keeping the last valid map.
	/// This server's own entry is skipped, so every server can share one file. A packet for
	/// a server missing from it is dropped.
	#[usage(
		name = "listen-lb-forward-peers",
		long = "listen-lb-forward-peers",
		env = "MOQ_LISTEN_LB_FORWARD_PEERS",
		setting = "listen.lb.forward.peers"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub peers: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for Forward {
	/// Redact an inline key: the relay traces its whole resolved config.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Forward")
			.field("bind", &self.bind)
			.field("key", &self.key.as_deref().map(crate::secret::Redacted))
			.field("peers", &self.peers)
			.finish()
	}
}

impl Forward {
	/// Whether any forwarding setting is present.
	pub(crate) fn configured(&self) -> bool {
		self.bind.is_some() || self.key.is_some() || self.peers.is_some()
	}
}
