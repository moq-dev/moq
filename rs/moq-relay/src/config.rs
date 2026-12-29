use anyhow::Context;
use moq_tokio::tls;
use serde::{Deserialize, Serialize};

use crate::{auth, builder::Hooks, cache, cluster, stats};
#[cfg(feature = "web")]
use crate::{internal, web};

/// Top-level relay configuration, as a composable args group.
///
/// Loadable from CLI arguments, environment variables, or (with `toml`) a TOML file.
/// Precedence is CLI > env > file > defaults.
///
/// `usage_rs::Args` rather than `usage_rs::Cli` on purpose: the program-level parts (a
/// name, a version, the completion command) belong to whichever binary owns the
/// process, and a `Cli` cannot be `#[usage(flatten)]`ed into another one. Keeping
/// them off this type is what lets an embedder put the relay's whole flag surface
/// inside its own CLI instead of re-declaring it and drifting on every flag added
/// here. This binary wraps it in
/// a private `Cli` that adds those program-level parts; [`spec`] exposes the
/// resulting command line.
///
/// Plain data: what no flag or file can say goes on the [`Builder`](crate::Builder) from
/// [`Relay::builder`](crate::Relay::builder).
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// The QUIC/TLS configuration for the client. (clustering only)
	#[usage(flatten, help_heading = "Connect")]
	#[serde(default)]
	pub connect: moq_tokio::connect::Config,

	/// The released `[client]` table, kept so [`Config::resolve`] can name `[connect]`.
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) client: Option<moq_tokio::connect::Peer>,

	/// The released `--connect` and `--connect-token`, which the relay never dialed:
	/// parsed only so [`Config::resolve`] can name `[cluster]` instead.
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) target: Target,

	/// The QUIC/TLS configuration for the server.
	#[usage(flatten, help_heading = "Listen")]
	#[serde(default)]
	pub listen: crate::listen::Config,

	/// The released `[server]` table, kept so [`Config::resolve`] can name `[listen]`.
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) server: Option<crate::listen::Config>,

	/// Authentication configuration.
	#[usage(flatten, help_heading = "Auth")]
	#[serde(default)]
	pub auth: auth::Config,

	/// Cluster configuration.
	#[usage(flatten, help_heading = "Cluster")]
	#[serde(default)]
	pub cluster: cluster::Config,

	/// Experimental `kixel-00-wip` connections, preferred to every MoQ version, each carrying a
	/// peer's MoQ session and its 1:1 byte-stream tunnels. Off by default.
	#[cfg(feature = "_kixel")]
	#[usage(flatten, help_heading = "Kixel")]
	#[serde(default)]
	pub kixel: crate::kixel::Config,

	/// The same field, private until `kixel-00-wip` graduates.
	#[cfg(not(feature = "_kixel"))]
	#[usage(flatten, help_heading = "Kixel")]
	#[serde(default)]
	pub(crate) kixel: crate::kixel::Config,

	/// Request and transport limits grouped by client and cluster-peer role.
	#[usage(flatten, help_heading = "Tuning")]
	pub limits: crate::limits::Config,

	/// QUIC transport tuning (`--quic-*`), shared by the dial and accept sides:
	/// these knobs mean the same thing whichever way the connection was opened.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub quic: moq_tokio::quic::Config,

	/// Log configuration.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub log: moq_tokio::Log,

	/// How QUIC work is laid out over threads: one worker per core on Linux, one receive
	/// thread and a shared pool elsewhere.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub runtime: crate::runtime::Config,

	/// Optionally run a TCP HTTP/WebSocket server.
	#[cfg(feature = "web")]
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub web: web::Config,

	/// Stats collection and publishing. Off by default, or aggregate totals for
	/// `/metrics` when `internal.listen` is set; see `stats.mode`.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub stats: stats::Config,

	/// Group cache sizing. Targets 10% of memory free unless `cache.capacity` or
	/// `cache.headroom` says otherwise; `cache.headroom = "none"` removes that bound.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub cache: cache::Config,

	/// Internal (ops) listener for `/metrics`, `/health`, `/ready`, and `/nodes`. Disabled unless
	/// `internal.listen` is set.
	#[cfg(feature = "web")]
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub internal: internal::Config,

	/// Handing this relay's sockets to the relay that replaces it, so an upgrade
	/// serves the new process beside the old one. Disabled unless `handoff.socket` is set.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub handoff: crate::handoff::Config,

	/// How long accepted sessions may keep running after a shutdown signal, or
	/// after their lease asks them to reconnect, e.g. "10s" or "500ms". The first
	/// signal sends every session a GOAWAY and waits up to this long for clients
	/// to reconnect elsewhere before force-closing them, exiting as soon as they
	/// have all left and the public HTTP responses in flight have ended; a second signal exits immediately. A lease revoked with
	/// `reconnect` drains its session the same way while the relay keeps running.
	/// Zero closes sessions at once on shutdown, with no GOAWAY they would have no
	/// time to act on; a reconnect closes its session at once with `GoawayTimeout`,
	/// likely before its GOAWAY is written. Defaults to 10 seconds.
	#[usage(
		help_heading = "Tuning",
		hide_short_help,
		name = "drain-timeout",
		long = "drain-timeout",
		env = "MOQ_DRAIN_TIMEOUT",
		setting = "drain_timeout"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub drain_timeout: Option<moq_tokio::cli::Duration>,

	/// If provided, load the configuration from this file.
	#[cfg(feature = "toml")]
	#[serde(default)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("toml"))]
	pub file: Option<String>,

	/// Provenance from the last load, skipped in TOML.
	#[usage(skip)]
	#[serde(skip)]
	origins: moq_tokio::cli::Origins,
}

/// Top-level relay configuration, loadable from CLI arguments, environment
/// variables, or a TOML file.
//
// NB: the lines above are the `--help` description, not documentation. Usage
// renders a `Cli`'s doc comment as the program's about text, so anything written
// there is printed to users verbatim, rustdoc link syntax and all. The rationale
// for this type belongs in this ordinary comment instead.
//
// `Cli` is `Config` plus the program-level parts, which exists so `Config` can
// stay flattenable. Private, because it is an implementation detail of THIS
// binary: an embedder declares its own and flattens `Config` into it, so nothing
// outside needs to name this one. What callers do need -- the program's spec,
// for completions, docs, and the released-flag test -- is `spec`.
#[derive(usage_rs::Cli, Clone, Debug)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "moq-relay", version = env!("CARGO_PKG_VERSION"))]
#[usage(completion, settings, unknown_env(prefix = "MOQ_"))]
struct Cli {
	#[usage(flatten)]
	config: Config,
	/// Use alone to GET an HTTP(S) URL (default path /health). Exit 0 on 2xx, 1 otherwise.
	#[usage(long = "healthcheck", value_name = "URL")]
	healthcheck: Option<String>,
}

/// The released dial-target flags a relay never read, kept hidden to name their replacement.
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Target {
	#[usage(name = "connect", long = "connect", env = "MOQ_CONNECT", hide = true)]
	url: Option<String>,
	#[usage(
		name = "connect-token",
		long = "connect-token",
		env = "MOQ_CONNECT_TOKEN",
		hide = true
	)]
	tokens: Option<String>,
}

/// The `moq-relay` binary's own command-line spec: every flag and environment
/// variable it accepts.
///
/// Deliberately a free function rather than a method on [`Config`]. The spec is
/// the PROGRAM's, and `Config` is a composable fragment -- an embedder that
/// flattens it has its own spec, so `Config::spec()` would hand back the wrong
/// one and read as though it were theirs.
pub fn spec() -> &'static usage_rs::spec::Spec<'static> {
	Cli::spec()
}

/// Every setting the relay merges, as its flags declare them.
pub(crate) const fn registry() -> usage_rs::config::Registry {
	Cli::SETTINGS_REGISTRY
}

/// What a relay command line asks for, from [`Config::parse_and_merge`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Parsed {
	/// Run the relay with this configuration.
	Run(Box<Config>),
	/// Print this answer to `--help`, `--version`, or a shell completion request
	/// to stdout and exit 0.
	Answer(String),
}

impl Config {
	/// Resolve the shutdown grace period after command-line overrides.
	pub(crate) fn drain_timeout(&self) -> std::time::Duration {
		self.drain_timeout
			.map(Into::into)
			.unwrap_or(crate::DEFAULT_DRAIN_TIMEOUT)
	}

	/// Parses configuration from CLI arguments, optionally merging with a
	/// TOML file specified via the positional `file` argument, and refuses any
	/// `MOQ_*` variable the relay does not read. Also initializes the logger.
	///
	/// The binary's entry point: a command line asking for help, the version, or
	/// a completion prints the answer and exits 0, as clap's `parse` does.
	/// [`Self::parse_and_merge`] returns it instead.
	pub fn load() -> anyhow::Result<Self> {
		// Exits on a wrong command line too: its message is already rendered with an
		// `error:` prefix, which returning it from `main` would repeat.
		let config = match Self::parse_or_answer(std::env::args_os())? {
			Ok(config) => config,
			Err(answer) => answer.exit(),
		};
		config.log.init()?;
		if tracing::enabled!(tracing::Level::TRACE) {
			let mut redacted = config.clone();
			redacted.cluster.node = config
				.cluster
				.lan_node()
				.ok()
				.flatten()
				.map(|url| moq_tokio::RedactedUrl::new(&url).to_string());
			tracing::trace!(config = ?redacted, "final config");
		}
		Ok(config)
	}

	/// Parse `args` (the program name first) without exiting or touching the logger.
	///
	/// Merge CLI, environment, then TOML, then declared defaults.
	///
	/// Precedence is CLI > env > file > defaults, declared in
	/// `moq_tokio::cli::Merge` with the `toml` feature. Presence comes from what the parser and the
	/// environment actually supplied, so a file that sets a list to empty or a
	/// bool to false survives.
	///
	/// Help, version, and completion requests are questions rather than failures,
	/// so they come back as [`Parsed::Answer`]; a wrong command line is an error.
	pub fn parse_and_merge<I, T>(args: I) -> anyhow::Result<Parsed>
	where
		I: IntoIterator<Item = T>,
		T: Into<std::ffi::OsString> + Clone,
	{
		match Self::parse_or_answer(args)? {
			Ok(config) => Ok(Parsed::Run(Box::new(config))),
			Err(answer) if answer.is_question() => Ok(Parsed::Answer(answer.message().to_string())),
			Err(answer) => anyhow::bail!("{}", answer.message()),
		}
	}

	/// [`Self::parse_and_merge`], keeping a wrong command line apart from a failed merge.
	fn parse_or_answer<I, T>(args: I) -> anyhow::Result<Result<Self, moq_tokio::cli::Answer>>
	where
		I: IntoIterator<Item = T>,
		T: Into<std::ffi::OsString> + Clone,
	{
		let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
		// `#[usage(completion)]` installs the `__complete_word__` interception in the
		// generated `parse()`, which this loader does not use: without this the request
		// would reach the ordinary grammar and be refused.
		if let Some(reply) = Cli::completion_request(args.get(1..).unwrap_or_default()) {
			return Ok(Err(moq_tokio::cli::Answer::Question(reply.to_string())));
		}
		let argv = args
			.iter()
			.skip(1)
			.map(std::ffi::OsString::as_os_str)
			.collect::<Vec<_>>();
		let (cli, cli_layer) = match Cli::parse_from_with_settings(&argv) {
			Ok(parsed) => parsed,
			Err(err) => {
				// Flattened groups have no hide_short_help attribute. Keep the full grammar for parsing.
				let mut spec = *spec();
				let mut page = *spec.root;
				let mut flags = page.flags.to_vec();
				for flag in &mut flags {
					let name = flag.flag.longs.first().copied().unwrap_or_default();
					if matches!(
						&err,
						usage_rs::Error::Help { long: false, .. } | usage_rs::Error::MissingArgsHelp { .. }
					) {
						flag.hide_env = true;
						flag.help = match name {
							"cluster-connect" => Some("Connect to these peer URLs."),
							"listen" | "listen-tls-cert" | "listen-tls-key" => flag.help,
							"listen-tls-generate" => Some("Generate a self-signed certificate for these hosts."),
							"auth-url" => Some("Ask this server to authorize sessions."),
							"auth-public" => Some("Allow anonymous access under this prefix."),
							_ => {
								flag.hide_short_help |= !flag.builtin;
								flag.help
							}
						};
					}
				}
				page.flags = &flags;
				spec.root = &page;
				return Ok(Err(moq_tokio::cli::answer(&spec, Cli::command(), &argv, err)));
			}
		};
		// The binary handles a standalone probe before loading relay settings.
		anyhow::ensure!(cli.healthcheck.is_none(), "--healthcheck must be used alone");
		let mut config = cli.config;
		config.merge(&cli_layer)?;
		Ok(Ok(config))
	}

	/// [`Self::parse_and_merge`] for a test that expects a configuration.
	#[cfg(test)]
	pub(crate) fn parse<I, T>(args: I) -> anyhow::Result<Self>
	where
		I: IntoIterator<Item = T>,
		T: Into<std::ffi::OsString> + Clone,
	{
		match Self::parse_and_merge(args)? {
			Parsed::Run(config) => Ok(*config),
			Parsed::Answer(answer) => anyhow::bail!("expected a configuration, got an answer: {answer}"),
		}
	}

	/// Load this relay's optional file, merge explicit CLI and environment values, and refuse obsolete settings.
	///
	/// Call once after the embedding CLI's `parse_from_with_settings`; only this relay
	/// fragment is replaced, so the root's CLI-only fields retain their parsed values.
	/// [`Self::source`] reports where each merged setting came from.
	#[cfg(feature = "toml")]
	pub fn merge(&mut self, cli: &usage_rs::config::CliLayer) -> anyhow::Result<()> {
		let file_path = self.file.clone();
		let file_body = file_path
			.as_ref()
			.map(|path| {
				std::fs::read_to_string(path)
					.with_context(|| format!("failed to read {path}"))
					.map(|source| (path.clone(), source))
			})
			.transpose()?;
		let file_value = file_body
			.as_ref()
			.map(|(path, source)| {
				toml::from_str::<toml::Value>(source).with_context(|| format!("failed to parse {path}"))
			})
			.transpose()?;
		let file = file_body
			.as_ref()
			.zip(file_value.as_ref())
			.map(|((path, _), value)| moq_tokio::cli::FileSource {
				path: std::path::Path::new(path),
				value,
			});
		self.merge_into(cli, &usage_rs::config::EnvLayer::from_process(), file)
	}

	/// Record CLI and environment provenance and refuse obsolete settings.
	/// Without a file, the parser has already populated every value.
	#[cfg(not(feature = "toml"))]
	pub fn merge(&mut self, cli: &usage_rs::config::CliLayer) -> anyhow::Result<()> {
		use usage_rs::config::{EnvLayer, Layers, resolve};

		let deprecated = self.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		let env = EnvLayer::from_process();
		let resolved =
			resolve(crate::settings(), Layers::new().then(cli).then(&env)).map_err(|err| anyhow::anyhow!("{err}"))?;
		self.origins = resolved.into();
		Ok(())
	}

	/// Merge CLI, environment, and optional TOML values into this relay fragment.
	///
	/// An embedding binary can parse its own flattened CLI once, then merge only
	/// its `relay` field. Other CLI-only fields remain untouched.
	#[cfg(feature = "toml")]
	fn merge_into(
		&mut self,
		cli: &usage_rs::config::CliLayer,
		env: &usage_rs::config::EnvLayer,
		file: Option<moq_tokio::cli::FileSource<'_>>,
	) -> anyhow::Result<()> {
		let mut deprecated = self.deprecated();
		// It has no TOML form, so the merge below would fail on it without saying what to do.
		anyhow::ensure!(
			!matches!(
				self.quic.congestion_control,
				Some(moq_tokio::quic::CongestionControl::Custom(_))
			),
			"a custom congestion controller is not configuration: set it with Builder::with_congestion_control"
		);
		let (merged, resolved) = moq_tokio::cli::Merge {
			registry: crate::settings(),
			cli,
			env,
			file,
		}
		.apply(self.clone())
		.map_err(|err| anyhow::anyhow!("{err}"))?;
		deprecated.extend(merged.deprecated());
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		*self = merged;
		self.origins = resolved;
		Ok(())
	}

	/// Where a dotted setting key got its value, when this config was loaded
	/// from the command line, environment, and an optional TOML file.
	pub fn source(&self, key: &str) -> Option<&str> {
		self.origins.origin_key(key).map(usage_rs::config::Origin::describe)
	}
}

impl Config {
	/// The released spellings in use across every section, each paired with what
	/// replaced it.
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut deprecated = self.quic.deprecated();
		deprecated.extend(self.listen.deprecated());
		deprecated.extend(self.connect.deprecated());
		deprecated.extend(self.cluster.deprecated());
		if let Some(server) = &self.server {
			deprecated.toml("[server]", "[listen]", None);
			deprecated.extend(server.deprecated());
		}
		if let Some(client) = &self.client {
			deprecated.toml("[client]", "[connect]", None);
			deprecated.extend(client.config.deprecated());
			// `[connect]` has no target: a released peer URL or token belongs in `[cluster]`.
			if client.target.url.is_some() || !client.target.deprecated().is_empty() {
				deprecated.toml(
					"[client] url",
					"cluster.connect",
					Some("the relay dials only its cluster peers"),
				);
			}
			if !client.target.tokens.is_empty() {
				deprecated.toml(
					"[client] tokens",
					"a `token` on a cluster.connect peer",
					Some("cluster.token takes a token file path"),
				);
			}
		}
		if self.target.url.is_some() {
			deprecated.changed(
				"--connect",
				Some("MOQ_CONNECT"),
				"--cluster-connect / MOQ_CLUSTER_CONNECT",
				"the relay dials only its cluster peers",
			);
		}
		if self.target.tokens.is_some() {
			deprecated.changed(
				"--connect-token",
				Some("MOQ_CONNECT_TOKEN"),
				"a `token` on a cluster.connect peer",
				"or a token file path in --cluster-token / MOQ_CLUSTER_TOKEN",
			);
		}
		deprecated
	}

	/// Check every setting against the others, then apply the relay's own defaults.
	///
	/// The one place settings that span sections are checked, so none is accepted
	/// here and then ignored or refused later. Released spellings are refused
	/// first because they configure nothing: a relay that booted anyway would be
	/// serving on defaults, with the deployment's own `--server-bind` and TLS
	/// material silently absent.
	pub(crate) fn resolve(mut self, hooks: Hooks) -> anyhow::Result<Resolved> {
		let deprecated = self.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		// First, since the sockets settle `runtime.workers`, which the checks below read.
		hooks
			.sockets
			.settle(&self.handoff, &mut self.runtime, hooks.listen_cids.is_some())?;
		if hooks.listen_cids.is_some() && self.listen.routing.lb.id.is_some() {
			anyhow::bail!(
				"with_listen_cids cannot be combined with listen.lb.id, which encodes its own connection IDs"
			);
		}
		anyhow::ensure!(
			hooks.listen_cids.is_none() || self.listen.config.serves_quic() || self.runtime.workers().is_some(),
			"with_listen_cids needs a QUIC listener (--listen)"
		);
		anyhow::ensure!(
			self.listen.config.cids.is_none(),
			"configure public connection IDs with Relay::builder(config).with_listen_cids(...)"
		);
		anyhow::ensure!(
			hooks.cluster_cids.is_none() || self.cluster.listen.bind.is_some(),
			"with_cluster_cids needs --cluster-listen"
		);
		// Here rather than at an endpoint, since io_uring workers and lazily built
		// dial clients would otherwise check `[quic]` late or never. `[limits.peer.quic]`
		// is checked by `Cluster::new`, which embedders call directly.
		self.quic.validate().context("invalid [quic]")?;
		self.connect
			.websocket
			.validate()
			.context("invalid [connect.websocket]")?;
		self.auth.validate_root()?;
		self.settle_workers();
		self.check_runtime(hooks.sockets.has_workers())?;
		self.check_dial_bind()?;
		self.check_handoff()?;
		#[cfg(all(feature = "web", feature = "metrics"))]
		self.stats.default_mode(self.internal.listen.is_some());
		self.stats.check(&self.cluster)?;
		self.stats.check_hooks(&hooks.stats)?;
		self.cluster.check_dials()?;
		self.kixel.check()?;
		let listen_hook = hooks.listen.configured();
		let tls = hooks.listen.resolve(self.listen.config.tls.clone())?;
		// A TCP bind with an unset TLS flag follows a configured server identity,
		// including one supplied by the embedder. Explicit false stays plaintext.
		let has_tls_identity = !tls.cert.is_empty()
			|| !tls.key.is_empty()
			|| !tls.generate.is_empty()
			|| tls.identity.is_some()
			|| tls.resolver.is_some();
		if self.listen.config.tcp.bind.is_some() {
			self.listen.config.tcp.tls = Some(self.listen.config.tcp.tls.unwrap_or(has_tls_identity));
		}
		// Refused rather than ignored, as the listener itself refuses unused TLS hooks.
		if !self.serves_tls()
			&& let Some(hook) = listen_hook
		{
			anyhow::bail!(
				"{hook} needs a listener that serves TLS: --listen, or --listen-tcp-bind with --listen-tcp-tls"
			);
		}
		let connect_tls = hooks.connect.resolve(self.connect.tls.clone())?;
		#[cfg(feature = "web")]
		let https_hooks = self.resolve_https(&tls, hooks.https)?;
		let peers = &mut self.cluster.listen;
		if peers.bind.is_some() && peers.cert.is_empty() && peers.key.is_empty() {
			peers.cert.clone_from(&tls.cert);
			peers.key.clone_from(&tls.key);
		}
		peers.check()?;
		anyhow::ensure!(
			hooks.cluster_provider.is_none() || peers.bind.is_some(),
			"with_cluster_provider needs --cluster-listen"
		);
		self.check_lan(&tls)?;
		// External auth treats a presented certificate as CA-verified. Only the
		// embedder knows to authorize these clients by fingerprint alone.
		anyhow::ensure!(
			!matches!(tls.client_auth, tls::ClientAuth::Any { .. }) || self.auth.is_empty(),
			"ClientAuth::Any verifies no chain, so it requires embedded admission without an auth source"
		);

		self.quic
			.max_streams
			.get_or_insert(moq_tokio::quic::DEFAULT_MAX_STREAMS);
		// A relay keeps the moq-transport object state it forwards across a moq-lite hop to
		// another relay. Only negotiated when both sides offer it, so other peers never see it.
		self.connect.ietf = true;
		// Name the relay ahead of its core unless the embedder set a name (empty omits it),
		// and dial cluster peers under the same name.
		let implementation = hooks
			.implementation
			.unwrap_or_else(|| format!("{} {}", crate::auth::RELAY, moq_net::IMPLEMENTATION));
		let mut quic = self.quic.clone();
		quic.congestion_control = quic.congestion_control.or(hooks.congestion_control);
		Ok(Resolved {
			config: self,
			quic,
			tls,
			connect_tls,
			implementation,
			healthy: hooks.healthy,
			cluster_shutdown: hooks.cluster_shutdown,
			cluster_provider: hooks.cluster_provider,
			listen_cids: hooks.listen_cids,
			cluster_cids: hooks.cluster_cids,
			sockets: hooks.sockets,
			stats: hooks.stats,
			#[cfg(feature = "web")]
			https_hooks,
		})
	}

	#[cfg(feature = "web")]
	fn resolve_https(&mut self, tls: &tls::Listen, mut hooks: web::Hooks) -> anyhow::Result<web::Hooks> {
		// Only certificates are shared. Each listener owns its client trust policy.
		let https = &mut self.web.https;
		if https.listen.is_some() && hooks.resolver.is_none() && https.cert.is_empty() && https.key.is_empty() {
			let files = !tls.cert.is_empty() || !tls.key.is_empty();
			if !files && tls.identity.is_none() && tls.resolver.is_none() && !tls.generate.is_empty() {
				// Generated here so both listeners serve one certificate; loading each would make two.
				let identity =
					moq_tokio::tls::Identity::generate(&tls.generate).context("check --listen-tls-generate")?;
				hooks.generated = Some(identity);
			} else {
				anyhow::ensure!(
					!tls.cert.is_empty() && tls.cert.len() == tls.key.len(),
					"web.https needs --web-https-cert and --web-https-key, a complete listen.tls pair (--listen-tls-cert and --listen-tls-key), or --listen-tls-generate without either file"
				);
				https.cert.clone_from(&tls.cert);
				https.key.clone_from(&tls.key);
			}
		}
		Ok(hooks)
	}

	/// Whether a listener serves the `listen.tls` identity: QUIC, or TCP with TLS.
	pub(crate) fn serves_tls(&self) -> bool {
		let tcp = &self.listen.config.tcp;
		self.runtime.workers().is_some()
			|| self.listen.config.serves_quic()
			|| (tcp.bind.is_some() && tcp.tls == Some(true))
	}

	/// Keep an `auto` relay the workers cannot serve on the shared runtime: one with no
	/// QUIC listener, which a group would open, or with a QUIC-LB server ID, which takes
	/// the connection ID bytes that steer packets to a worker. A count, or io_uring,
	/// stays as asked and is refused where it cannot be served.
	fn settle_workers(&mut self) {
		let served = self.listen.config.serves_quic() && self.listen.routing.lb.id.is_none();
		if self.runtime.workers == crate::runtime::Workers::Auto && !self.runtime.io_uring() && !served {
			self.runtime.workers = crate::runtime::Workers::Shared;
		}
	}

	/// Refuse worker options that need a worker group, or a build, this relay lacks.
	/// `supplied` says that an embedder bound the workers' sockets.
	fn check_runtime(&self, supplied: bool) -> anyhow::Result<()> {
		let workers = self.runtime.workers().is_some();
		anyhow::ensure!(
			!self.runtime.pin.unwrap_or_default() || workers,
			"runtime.pin requires QUIC workers (runtime.workers)"
		);
		let io_uring = self.runtime.io_uring();
		anyhow::ensure!(
			!io_uring || workers,
			"runtime.io_uring requires QUIC workers (runtime.workers)"
		);
		// The io_uring workers never default a bind: unset means stream-only when a
		// tcp/unix listener is configured, which they cannot serve. Supplied sockets
		// already have an address.
		anyhow::ensure!(
			!io_uring || supplied || self.listen.config.bind.is_some(),
			"runtime.io_uring requires listen.bind"
		);
		#[cfg(not(feature = "uring"))]
		anyhow::ensure!(!io_uring, "runtime.io_uring requires the uring feature");
		#[cfg(all(feature = "uring", not(uring)))]
		anyhow::ensure!(
			!io_uring,
			"runtime.io_uring needs Linux on x86_64, aarch64, riscv64, loongarch64, or powerpc64"
		);
		// Refused rather than ignored: a group is the whole point of the setting, and
		// silently serving from the shared runtime instead would look like it worked.
		Ok(())
	}

	/// Whether cluster dials leave from a tokio QUIC listener, as `Relay::load` wires
	/// them: the cluster port, else the QUIC port unless the io_uring workers own it.
	fn dials_from_listener(&self) -> bool {
		self.cluster.listen.bind.is_some()
			|| (!self.runtime.io_uring() && (self.listen.config.serves_quic() || self.runtime.workers().is_some()))
	}

	/// Refuse a dial bind that cluster dials would not use.
	fn check_dial_bind(&self) -> anyhow::Result<()> {
		let dials = self.cluster.dials_statics() || self.cluster.lan.enabled();
		anyhow::ensure!(
			!(dials && self.dials_from_listener() && self.connect.bind.is_some()),
			"connect.bind does not apply to cluster dials, which leave from the QUIC listener: leave it unset"
		);
		Ok(())
	}

	/// Refuse a handoff this relay could not carry out.
	fn check_handoff(&self) -> anyhow::Result<()> {
		// A stand-in whose relay cannot take over would leave the old relay serving
		// after every restart, and the new one failing to bind beside it.
		anyhow::ensure!(
			!self.handoff.supervise.unwrap_or_default() || self.handoff.socket.is_some(),
			"handoff.supervise needs handoff.socket"
		);
		if self.handoff.socket.is_none() {
			return Ok(());
		}
		anyhow::ensure!(cfg!(target_os = "linux"), "handoff.socket is Linux-only");
		// Without a tokio QUIC listener to dial from, static and API peers share one dial
		// socket of their own, which on a fixed port is bound at startup and not handed on:
		// a successor could not bind it beside the relay it replaces.
		anyhow::ensure!(
			self.dials_from_listener() || !self.cluster.dials_statics() || self.connect.resolve().bind.port() == 0,
			"handoff.socket cannot hand on the cluster's dial socket: give --connect-bind port 0"
		);
		// Its socket is bound outside the handed-on groups, so a successor could not
		// bind it beside the relay it replaces.
		anyhow::ensure!(
			self.cluster.listen.bind.is_none(),
			"handoff.socket cannot hand on --cluster-listen's socket"
		);
		// The QUIC port is handed on as a reuseport group with room for a successor,
		// which only a worker group binds.
		anyhow::ensure!(
			self.runtime.workers().is_some() || self.runtime.io_uring() || !self.listen.config.serves_quic(),
			"handoff.socket requires QUIC workers (runtime.workers): the QUIC port is handed on as a worker group"
		);
		Ok(())
	}

	/// Refuse LAN discovery this relay cannot advertise or dial.
	fn check_lan(&self, tls: &tls::Listen) -> anyhow::Result<()> {
		if !self.cluster.lan.enabled() {
			return Ok(());
		}
		// The io_uring workers always bind QUIC (`check_runtime` requires their bind). The
		// tokio workers bind the default address when `--listen` is unset.
		let tokio = self.listen.config.serves_quic() || self.runtime.workers().is_some();
		anyhow::ensure!(
			self.runtime.io_uring() || tokio,
			"--cluster-lan needs a QUIC listener (--listen) to advertise. See https://doc.moq.dev/bin/relay/cluster."
		);
		anyhow::ensure!(
			pins_lan_fingerprint(tls) || self.cluster.node.is_some(),
			"`--cluster-lan` needs `--cluster-node <self-url>` or a generated certificate to advertise. \
			 See https://doc.moq.dev/bin/relay/cluster."
		);
		cluster::Cluster::validate_lan_versions(&self.connect, &self.listen.config)
	}
}

/// Whether LAN discovery advertises the first loaded certificate's fingerprint for peers to pin.
///
/// Only a certificate generated or supplied in memory is pinned, and never next to
/// a resolver: it may serve the name peers dial with a certificate that isn't the
/// first loaded one, so peers verify by name instead.
fn pins_lan_fingerprint(tls: &tls::Listen) -> bool {
	(!tls.generate.is_empty() || tls.identity.is_some()) && tls.resolver.is_none()
}

/// A [`Config`] and its [`Hooks`] that passed [`Config::resolve`], with the relay's
/// defaults applied: the only form [`Builder::load`](crate::Builder::load) assembles from.
pub(crate) struct Resolved {
	/// The checked settings, still plain data. The fields below replace its `quic`,
	/// `listen.tls`, and `connect.tls`.
	pub config: Config,
	/// The transport settings, paced by the embedder's controller where the config names none.
	pub quic: moq_tokio::quic::Config,
	/// The public listener's TLS policy.
	pub tls: tls::Listen,
	/// The policy cluster dials run under, and whose client identity the auth and API servers see.
	pub connect_tls: tls::Connect,
	/// What this relay names itself to every client and peer.
	pub implementation: String,
	pub healthy: Option<std::time::Duration>,
	pub cluster_shutdown: Option<crate::shutdown::Observer>,
	pub cluster_provider: Option<moq_tokio::crypto::Provider>,
	/// Public listener CID generators supplied through the builder.
	pub listen_cids: Option<moq_tokio::quic::Cids>,
	/// Cluster listener CID generators supplied through the builder.
	pub cluster_cids: Option<moq_tokio::quic::Cids>,
	/// The listening sockets the embedder bound.
	pub sockets: crate::handoff::Supplied,
	pub stats: stats::Hooks,
	#[cfg(feature = "web")]
	pub https_hooks: web::Hooks,
}

impl Resolved {
	/// Whether LAN discovery advertises the first loaded certificate's fingerprint.
	pub fn pins_lan_fingerprint(&self) -> bool {
		pins_lan_fingerprint(&self.tls)
	}
}

#[cfg(test)]
#[expect(deprecated, reason = "tests cover the legacy stats.enabled compatibility input")]
mod tests;
