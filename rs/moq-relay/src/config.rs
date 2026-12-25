use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{auth, cache, cluster, internal, stats, web};

/// Top-level relay configuration, as a composable args group.
///
/// Loadable from CLI arguments, environment variables, or a TOML file.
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
#[derive(usage_rs::Args, Clone, Debug, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
#[derive(Default)]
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
	///
	/// With `tls.any_client_cert`, use embedded admissions and authorize only
	/// the fingerprint. Client names and issuers are untrusted.
	#[usage(flatten, help_heading = "Listen")]
	#[serde(default)]
	pub listen: moq_tokio::listen::Config,

	/// The released `[server]` table, kept so [`Config::resolve`] can name `[listen]`.
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) server: Option<moq_tokio::listen::Config>,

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

	/// How QUIC work is laid out over threads. One receive thread and a shared pool unless
	/// `runtime.workers` is set.
	#[usage(flatten, help_heading = "Tuning")]
	#[serde(default)]
	pub runtime: crate::runtime::Config,

	/// Optionally run a TCP HTTP/WebSocket server.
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
	/// have all left; a second signal exits immediately. A lease revoked with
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

	/// Separate final drain for the dedicated cluster listener and dialed peer links.
	///
	/// By default peers drain with every other session. To keep them serving,
	/// create a [trigger and observer](crate::shutdown::Observer::new) and set
	/// this observer before [loading the relay](crate::Relay::load). Starting
	/// [the relay drain](crate::Relay::shutdown_trigger) then refuses new external
	/// connections immediately. After the external sessions drain, the relay
	/// continues serving peers until you start the final trigger. Starting the
	/// final trigger first starts both drains. Keep the trigger until you fire it,
	/// even after a shutdown signal or socket handoff.
	///
	/// Peers on public ports still drain with clients. Closing the web listeners
	/// also ends the RTMP incoming stream. The final timeout bounds peer shutdown
	/// only. Lease reconnects and token rotation still use `drain_timeout`.
	#[usage(skip)]
	#[serde(skip)]
	pub cluster_shutdown: Option<crate::shutdown::Observer>,

	/// If provided, load the configuration from this file.
	#[serde(default)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("toml"))]
	pub file: Option<String>,

	/// Provenance from the last load, skipped in TOML.
	#[usage(skip)]
	#[serde(skip)]
	origins: Option<Origins>,
}

/// The merge's resolved values and provenance.
///
/// `Resolved` holds every setting's value verbatim, secrets included, and its derived
/// `Debug` prints them all, so [`Config`]'s `Debug` (and `Config::load`'s trace) would
/// bypass the redaction on `cluster::Peer` and `auth::Config`. Only provenance is read.
#[derive(Clone)]
struct Origins(usage_rs::config::Resolved);

impl std::fmt::Debug for Origins {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Origins(..)")
	}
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
}

/// The released dial-target flags a relay never read, kept hidden to name their replacement.
#[derive(usage_rs::Args, Clone, Debug, Default)]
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
	/// [`moq_tokio::cli::Merge`]. Presence comes from what the parser and the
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

	/// Merge CLI, environment, and optional TOML values into this relay fragment.
	///
	/// An embedding binary can parse its own flattened CLI once, then merge only
	/// its `relay` field. Other CLI-only fields remain untouched.
	fn merge_into(
		&mut self,
		cli: &usage_rs::config::CliLayer,
		env: &usage_rs::config::EnvLayer,
		file: Option<moq_tokio::cli::FileSource<'_>>,
	) -> anyhow::Result<()> {
		let mut deprecated = self.deprecated();
		// A file means a TOML round trip, which resets `#[serde(skip)]` fields, so the
		// settings an embedder sets programmatically are carried across it.
		let programmatic = Programmatic::of(self);
		let mut parsed = self.clone();
		// A custom controller has no TOML form, so serializing it would fail the merge.
		if programmatic.congestion_control.is_some() {
			parsed.quic.congestion_control = None;
		}
		let (merged, resolved) = moq_tokio::cli::Merge {
			registry: crate::settings(),
			cli,
			env,
			file,
		}
		.apply(parsed)
		.map_err(|err| anyhow::anyhow!("{err}"))?;
		deprecated.extend(merged.deprecated());
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		*self = merged;
		programmatic.restore(self);
		self.origins = Some(Origins(resolved));
		Ok(())
	}

	/// Where a dotted setting key got its value, when this config was loaded
	/// from the command line, environment, and an optional TOML file.
	pub fn source(&self, key: &str) -> Option<&str> {
		self.origins
			.as_ref()
			.and_then(|origins| origins.0.origin_key(key))
			.map(usage_rs::config::Origin::describe)
	}
}

impl Config {
	/// Returns whether LAN discovery advertises the first loaded certificate's
	/// fingerprint for peers to pin.
	///
	/// Only a certificate generated or supplied in memory is pinned, and never next to
	/// a resolver: it may serve the name peers dial with a certificate that isn't the
	/// first loaded one, so peers verify by name instead.
	pub(crate) fn pins_lan_fingerprint(&self) -> bool {
		let tls = &self.listen.tls;
		(!tls.generate.is_empty() || tls.identity.is_some()) && tls.resolver.is_none()
	}
}

/// The settings only an embedder can set, which no file or flag spells.
struct Programmatic {
	cluster_shutdown: Option<crate::shutdown::Observer>,
	stats_registry: moq_net::stats::Config,
	stats_observer: Option<moq_stats::produce::Observer>,
	listen_provider: Option<moq_tokio::crypto::Provider>,
	connect_provider: Option<moq_tokio::crypto::Provider>,
	https_provider: Option<moq_tokio::crypto::Provider>,
	cluster_provider: Option<moq_tokio::crypto::Provider>,
	identity: Option<moq_tokio::tls::Identity>,
	connect_identity: Option<moq_tokio::tls::Identity>,
	listen_reload: Option<moq_tokio::tls::ReloadTrigger>,
	connect_reload: Option<moq_tokio::tls::ReloadTrigger>,
	any_client_cert: bool,
	require: bool,
	resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
	https_resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
	acme_tls_alpn01: bool,
	listen_implementation: Option<String>,
	connect_implementation: Option<String>,
	healthy: Option<moq_tokio::cli::Duration>,
	/// Only a [`CongestionControl::Custom`] one: a named controller has a TOML spelling,
	/// so the file or flags may replace it.
	congestion_control: Option<moq_tokio::quic::CongestionControl>,
	#[cfg(feature = "test-support")]
	decline_solicit: (bool, bool),
}

impl Programmatic {
	fn of(config: &Config) -> Self {
		let tls = &config.listen.tls;
		Self {
			cluster_shutdown: config.cluster_shutdown.clone(),
			stats_registry: config.stats.registry.clone(),
			stats_observer: config.stats.observer.clone(),
			listen_provider: config.listen.tls.provider.clone(),
			connect_provider: config.connect.tls.provider.clone(),
			https_provider: config.web.https.provider.clone(),
			cluster_provider: config.cluster.listen.provider.clone(),
			identity: tls.identity.clone(),
			connect_identity: config.connect.tls.identity.clone(),
			listen_reload: tls.reload.clone(),
			connect_reload: config.connect.tls.reload.clone(),
			any_client_cert: tls.any_client_cert,
			require: tls.require,
			resolver: tls.resolver.clone(),
			https_resolver: config.web.https.resolver.clone(),
			acme_tls_alpn01: config.web.https.acme_tls_alpn01,
			listen_implementation: config.listen.implementation.clone(),
			connect_implementation: config.connect.implementation.clone(),
			healthy: config.connect.backoff.healthy,
			congestion_control: config
				.quic
				.congestion_control
				.clone()
				.filter(|cc| matches!(cc, moq_tokio::quic::CongestionControl::Custom(_))),
			#[cfg(feature = "test-support")]
			decline_solicit: (config.listen.decline_solicit, config.connect.decline_solicit),
		}
	}

	fn restore(self, config: &mut Config) {
		config.cluster_shutdown = self.cluster_shutdown;
		config.stats.registry = self.stats_registry;
		config.stats.observer = self.stats_observer;
		config.listen.tls.provider = self.listen_provider;
		config.connect.tls.provider = self.connect_provider;
		config.web.https.provider = self.https_provider;
		config.cluster.listen.provider = self.cluster_provider;
		let tls = &mut config.listen.tls;
		tls.identity = self.identity;
		tls.any_client_cert = self.any_client_cert;
		tls.require = self.require;
		tls.resolver = self.resolver;
		config.web.https.resolver = self.https_resolver;
		config.web.https.acme_tls_alpn01 = self.acme_tls_alpn01;
		config.connect.tls.identity = self.connect_identity;
		config.listen.tls.reload = self.listen_reload;
		config.connect.tls.reload = self.connect_reload;
		config.listen.implementation = self.listen_implementation;
		config.connect.implementation = self.connect_implementation;
		config.connect.backoff.healthy = self.healthy;
		// A controller the file or flags named wins over the embedder's custom one.
		if config.quic.congestion_control.is_none() {
			config.quic.congestion_control = self.congestion_control;
		}
		#[cfg(feature = "test-support")]
		{
			(config.listen.decline_solicit, config.connect.decline_solicit) = self.decline_solicit;
		}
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
	pub(crate) fn resolve(mut self) -> anyhow::Result<Resolved> {
		let deprecated = self.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		// Here rather than at an endpoint, since io_uring workers and lazily built
		// dial clients would otherwise check `[quic]` late or never. `[limits.peer.quic]`
		// is checked by `Cluster::new`, which embedders call directly.
		self.quic.validate().context("invalid [quic]")?;
		self.settle_workers();
		self.check_runtime()?;
		self.check_dial_bind()?;
		self.check_handoff()?;
		self.stats.default_mode(self.internal.listen.is_some());
		self.stats.check(&self.cluster)?;
		self.cluster.check_dials()?;
		self.kixel.check()?;
		// Only file pairs are shared. Each listener owns its client trust policy.
		let tls = &self.listen.tls;
		let https = &mut self.web.https;
		if https.listen.is_some() && https.resolver.is_none() && https.cert.is_empty() && https.key.is_empty() {
			anyhow::ensure!(
				!tls.cert.is_empty() && tls.cert.len() == tls.key.len(),
				"web.https needs --web-https-cert and --web-https-key or a complete listen.tls pair (--listen-tls-cert and --listen-tls-key)"
			);
			https.cert.clone_from(&tls.cert);
			https.key.clone_from(&tls.key);
		}
		let peers = &mut self.cluster.listen;
		if peers.bind.is_some() && peers.cert.is_empty() && peers.key.is_empty() {
			peers.cert.clone_from(&tls.cert);
			peers.key.clone_from(&tls.key);
		}
		peers.check()?;
		self.check_lan()?;
		// External auth treats a presented certificate as CA-verified. Only the
		// embedder knows to authorize these clients by fingerprint alone.
		anyhow::ensure!(
			!self.listen.tls.any_client_cert || self.auth.is_empty(),
			"listen.tls.any_client_cert requires embedded admission without an auth source"
		);

		self.quic
			.max_streams
			.get_or_insert(moq_tokio::quic::DEFAULT_MAX_STREAMS);
		// A relay keeps the moq-transport object state it forwards across a moq-lite hop to
		// another relay. Only negotiated when both sides offer it, so other peers never see it.
		self.listen.ietf = true;
		self.connect.ietf = true;
		// Name the relay ahead of its core unless the embedder set a name (empty omits it),
		// and dial cluster peers under the same name.
		let implementation = self
			.listen
			.implementation
			.get_or_insert_with(|| format!("{} {}", crate::auth::RELAY, moq_net::IMPLEMENTATION))
			.clone();
		self.connect.implementation = Some(implementation);
		Ok(Resolved(self))
	}

	/// Keep an `auto` relay the workers cannot serve on the shared runtime: one with no
	/// QUIC listener, which a group would open, or with a QUIC-LB server ID, which takes
	/// the connection ID bytes that steer packets to a worker. A count, or io_uring,
	/// stays as asked and is refused where it cannot be served.
	fn settle_workers(&mut self) {
		let served = self.listen.serves_quic() && self.listen.lb.id.is_none();
		if self.runtime.workers == crate::runtime::Workers::Auto && !self.runtime.io_uring && !served {
			self.runtime.workers = crate::runtime::Workers::Shared;
		}
	}

	/// Refuse worker options that need a worker group, or a build, this relay lacks.
	fn check_runtime(&self) -> anyhow::Result<()> {
		let workers = self.runtime.workers().is_some();
		anyhow::ensure!(
			!self.runtime.pin || workers,
			"runtime.pin requires QUIC workers (runtime.workers)"
		);
		let io_uring = self.runtime.io_uring();
		anyhow::ensure!(
			!io_uring || workers,
			"runtime.io_uring requires QUIC workers (runtime.workers)"
		);
		// The io_uring workers never default a bind: unset means stream-only when a
		// tcp/unix listener is configured, which they cannot serve.
		anyhow::ensure!(
			!io_uring || self.listen.bind.is_some(),
			"runtime.io_uring requires listen.bind"
		);
		#[cfg(not(uring))]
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
			|| (!self.runtime.io_uring() && (self.listen.serves_quic() || self.runtime.workers().is_some()))
	}

	/// Refuse a dial bind that cluster dials would not use.
	fn check_dial_bind(&self) -> anyhow::Result<()> {
		let dials = self.cluster.dials_statics() || self.cluster.lan.enabled;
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
			!self.handoff.supervise || self.handoff.socket.is_some(),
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
			self.runtime.workers().is_some() || self.runtime.io_uring() || !self.listen.serves_quic(),
			"handoff.socket requires QUIC workers (runtime.workers): the QUIC port is handed on as a worker group"
		);
		Ok(())
	}

	/// Refuse LAN discovery this relay cannot advertise or dial.
	fn check_lan(&self) -> anyhow::Result<()> {
		if !self.cluster.lan.enabled {
			return Ok(());
		}
		// The io_uring workers always bind QUIC (`check_runtime` requires their bind). The
		// tokio workers bind the default address when `--listen` is unset.
		let tokio = self.listen.serves_quic() || self.runtime.workers().is_some();
		anyhow::ensure!(
			self.runtime.io_uring() || tokio,
			"--cluster-lan needs a QUIC listener (--listen) to advertise. See https://doc.moq.dev/bin/relay/cluster."
		);
		anyhow::ensure!(
			self.pins_lan_fingerprint() || self.cluster.node.is_some(),
			"`--cluster-lan` needs `--cluster-node <self-url>` or a generated certificate to advertise. \
			 See https://doc.moq.dev/bin/relay/cluster."
		);
		cluster::Cluster::validate_lan_versions(&self.connect, &self.listen)
	}
}

/// A [`Config`] whose settings passed [`Config::resolve`], with the relay's
/// defaults applied: the only form [`Relay::load`](crate::Relay::load) assembles from.
#[derive(Clone, Debug)]
pub(crate) struct Resolved(Config);

impl Resolved {
	/// The checked settings, to take apart.
	pub(crate) fn into_inner(self) -> Config {
		self.0
	}
}

impl std::ops::Deref for Resolved {
	type Target = Config;

	fn deref(&self) -> &Config {
		&self.0
	}
}

#[cfg(test)]
#[expect(deprecated, reason = "tests cover the legacy stats.enabled compatibility input")]
mod tests {
	use super::*;

	/// Each renamed setting: its old flag, old variable, a value equal to the old default,
	/// and the replacement its refusal names.
	const OBSOLETE_ROLE_SOURCES: [(&str, &str, &str, &str); 2] = [
		(
			"--cluster-connect-api",
			"MOQ_CLUSTER_CONNECT_API",
			"peers.json",
			"--cluster-api-url",
		),
		(
			"--cluster-connect-api-tls-root",
			"MOQ_CLUSTER_CONNECT_API_TLS_ROOT",
			"api.pem",
			"--cluster-api-root",
		),
	];

	/// Renames refuse an explicit variable even when its value equals the old default.
	#[test]
	fn role_config_refuses_obsolete_env() {
		let env = OBSOLETE_ROLE_SOURCES
			.iter()
			.fold(test_env::Env::default(), |env, (_, var, value, _)| env.set(var, value));
		if !env.isolate() {
			return;
		}
		let error = Config::parse(["moq-relay"]).unwrap_err().to_string();
		for (_, var, _, replacement) in OBSOLETE_ROLE_SOURCES {
			assert!(error.contains(var) && error.contains(replacement), "{var}: {error}");
		}
	}

	/// Renames refuse an explicit flag or file setting even when its value equals the old default.
	#[test]
	fn role_config_refuses_obsolete_sources() {
		if !test_env::Env::without(&OBSOLETE_ROLE_SOURCES.map(|(_, var, _, _)| var)).isolate() {
			return;
		}
		for (flag, _, value, replacement) in OBSOLETE_ROLE_SOURCES {
			let error = Config::parse(["moq-relay", flag, value]).unwrap_err().to_string();
			assert!(error.contains(flag) && error.contains(replacement), "{error}");
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("obsolete.toml");
		for (body, replacement) in [
			("[cluster]\nconnect_api = 'peers.json'", "[cluster.api] url"),
			("[cluster]\nconnect_api_tls_root = []", "[cluster.api] root"),
		] {
			std::fs::write(&path, body).unwrap();
			let error = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()]).unwrap_err();
			assert!(error.to_string().contains(replacement), "{body}: {error}");
		}
	}

	/// The SETUP extensions are no setting: the relay always offers `ietf` on its own links,
	/// and a file naming either table is refused.
	#[test]
	fn extension_tables_are_refused() {
		let dir = tempfile::tempdir().unwrap();
		for table in [
			"[listen.extensions]\nietf = true\n",
			"[connect.extensions]\nsolicit = false\n",
		] {
			let path = dir.path().join("relay.toml");
			std::fs::write(&path, table).unwrap();
			let parsed = Config::parse([std::ffi::OsString::from("moq-relay"), path.into()]);
			assert!(parsed.is_err(), "{table}");
		}
	}

	#[test]
	fn session_limits_merge_without_crossing_peer_policy() {
		if !test_env::Env::without(&[
			"MOQ_LIMITS_CLIENT_ANNOUNCES",
			"MOQ_LIMITS_PEER_ANNOUNCES",
			"MOQ_LIMITS_CLIENT_TRACKS",
			"MOQ_LIMITS_PEER_TRACKS",
			"MOQ_LIMITS_CLIENT_RANGES",
			"MOQ_LIMITS_CLIENT_LIVE_EDGES",
			"MOQ_LIMITS_PEER_LIVE_EDGES",
		])
		.isolate()
		{
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("limits.toml");
		std::fs::write(&path, "[limits.client]\nannounces = 7\n[limits.peer]\nannounces = 90\n").unwrap();
		let config = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()]).unwrap();
		assert_eq!(config.limits.client.resolve().unwrap().announces, 7);
		assert_eq!(config.limits.peer.resolve().unwrap().announces, 90);
		// Listed tracks keep their own defaults, apart from `announces`.
		assert_eq!(config.limits.client.resolve().unwrap().tracks, 1000);
		assert_eq!(config.limits.peer.resolve().unwrap().tracks, 100000);
		assert_eq!(config.limits.client.resolve().unwrap().ranges, Some(1000));
		assert_eq!(config.limits.peer.resolve().unwrap().ranges, None);
		// Clients are bounded by default; a peer link carrying every publisher is not.
		assert_eq!(config.limits.client.resolve().unwrap().live_edges, Some(256 << 20));
		assert_eq!(config.limits.peer.resolve().unwrap().live_edges, None);
		let config = Config::parse([
			std::ffi::OsString::from("moq-relay"),
			path.clone().into(),
			"--limits-client-announces=0".into(),
			"--limits-peer-tracks=5".into(),
			"--limits-client-ranges=3".into(),
			"--limits-client-live-edges=none".into(),
			"--limits-peer-live-edges=1024".into(),
		])
		.unwrap();
		assert_eq!(config.limits.client.resolve().unwrap().announces, 0);
		assert_eq!(config.limits.peer.resolve().unwrap().announces, 90);
		assert_eq!(config.limits.client.resolve().unwrap().tracks, 1000);
		assert_eq!(config.limits.peer.resolve().unwrap().tracks, 5);
		assert_eq!(config.limits.client.resolve().unwrap().ranges, Some(3));
		assert_eq!(config.limits.client.resolve().unwrap().live_edges, None);
		assert_eq!(config.limits.peer.resolve().unwrap().live_edges, Some(1024));
		// The released zero for no bound fails loudly rather than shedding every live edge.
		let config = Config::parse([
			std::ffi::OsString::from("moq-relay"),
			path.into(),
			"--limits-client-live-edges=0".into(),
		])
		.unwrap();
		let err = config.limits.client.resolve().unwrap_err().to_string();
		assert!(err.contains("none"), "{err}");
	}

	/// `[limits.peer.quic]` mirrors `[quic]`'s keys without touching `[quic]` itself.
	#[test]
	fn peer_quic_table_merges_with_flags() {
		if !test_env::Env::without(&[
			"MOQ_QUIC_MAX_STREAMS",
			"MOQ_QUIC_PING_INTERVAL",
			"MOQ_LIMITS_PEER_QUIC_MAX_STREAMS",
			"MOQ_LIMITS_PEER_QUIC_RECEIVE_WINDOW",
			"MOQ_LIMITS_PEER_QUIC_SEND_WINDOW",
			"MOQ_LIMITS_PEER_QUIC_PING_INTERVAL",
		])
		.isolate()
		{
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("peer-quic.toml");
		std::fs::write(
			&path,
			"[quic]\nmax_streams = 4\n[limits.peer.quic]\nmax_streams = 64\nsend_window = 1000\nping_interval = \"500ms\"\n",
		)
		.unwrap();
		let config = Config::parse([
			std::ffi::OsString::from("moq-relay"),
			path.into(),
			"--limits-peer-quic-receive-window=2000".into(),
		])
		.unwrap();
		assert_eq!(config.quic.max_streams, Some(4));
		assert_eq!(config.limits.peer.quic.max_streams.get(), 64);
		assert_eq!(config.limits.peer.quic.receive_window.get(), 2000);
		assert_eq!(config.limits.peer.quic.send_window.get(), 1000);
		assert_eq!(config.quic.ping_interval, None);
		assert_eq!(
			config.limits.peer.quic.ping_interval,
			Some(std::time::Duration::from_millis(500).into())
		);

		assert!(toml::from_str::<Config>("[limits.peer]\nmax_streams = 64\n").is_err());
	}

	/// A zero peer stream limit or window would wedge the connection, so it never parses.
	#[test]
	fn zero_peer_quic_limits_are_refused() {
		if !test_env::Env::without(&[
			"MOQ_LIMITS_PEER_QUIC_MAX_STREAMS",
			"MOQ_LIMITS_PEER_QUIC_RECEIVE_WINDOW",
			"MOQ_LIMITS_PEER_QUIC_SEND_WINDOW",
		])
		.isolate()
		{
			return;
		}
		for key in ["max_streams", "receive_window", "send_window"] {
			assert!(
				toml::from_str::<Config>(&format!("[limits.peer.quic]\n{key} = 0\n")).is_err(),
				"{key}"
			);
		}
		for flag in [
			"--limits-peer-quic-max-streams=0",
			"--limits-peer-quic-receive-window=0",
			"--limits-peer-quic-send-window=0",
		] {
			assert!(
				Config::parse([std::ffi::OsString::from("moq-relay"), flag.into()]).is_err(),
				"{flag} must be refused"
			);
		}
	}

	#[test]
	fn packaged_service_arguments() {
		let unit = include_str!("../../../packaging/moq-relay/moq-relay.service");
		let command = unit.lines().find_map(|line| line.strip_prefix("ExecStart=")).unwrap();
		let mut args = command.split_whitespace();
		assert_eq!(args.next(), Some("/usr/bin/moq-relay"));
		let args: Vec<_> = args.map(std::ffi::OsStr::new).collect();
		let cli = Cli::parse_from(&args).expect("packaged service arguments must parse");
		assert_eq!(cli.config.file.as_deref(), Some("/etc/moq-relay/relay.toml"));
	}

	/// The relay's own default still applies once the released spellings are gone.
	#[test]
	fn the_relay_default_applies() {
		if !test_env::Env::without(&["MOQ_QUIC_MAX_STREAMS", "MOQ_SERVER_QUIC_MAX_STREAMS"]).isolate() {
			return;
		}

		let config = Cli::parse_from(&[std::ffi::OsStr::new("--quic-max-streams"), std::ffi::OsStr::new("4096")])
			.unwrap()
			.config;
		let config = config.resolve().expect("current spellings");
		assert_eq!(config.quic.max_streams, Some(4096));

		let config = Cli::parse_from(&[]).unwrap().config;
		let config = config.resolve().expect("current spellings");
		assert_eq!(config.quic.max_streams, Some(crate::DEFAULT_MAX_STREAMS));
	}

	/// The environment picks the congestion controller by algorithm name.
	#[test]
	fn congestion_control_from_the_environment() {
		if !test_env::Env::default()
			.set("MOQ_QUIC_CONGESTION_CONTROL", "unlimited")
			.isolate()
		{
			return;
		}
		let config = Config::parse(["moq-relay"]).unwrap();
		assert_eq!(
			config.quic.congestion_control,
			Some(moq_tokio::quic::CongestionControl::Unlimited)
		);
	}

	/// A released family name in a file stops the relay, naming the algorithms.
	#[test]
	fn congestion_family_in_a_file_refuses_to_boot() {
		if !test_env::Env::without(&["MOQ_QUIC_CONGESTION_CONTROL"]).isolate() {
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("relay.toml");
		std::fs::write(&path, "[quic]\ncongestion_control = \"delay\"\n").unwrap();
		let err = Config::parse(["moq-relay", path.to_str().unwrap()]).expect_err("a family name must not boot");
		let err = format!("{err:#}");
		for name in ["kbr", "bbr", "cubic", "unlimited"] {
			assert!(err.contains(name), "{err}");
		}
	}

	// The backslash is what a quoting renderer would escape, so a substring scrub would miss it.
	const MALFORMED_URL: &str = r"https://user:fixture-pass@example:bad/?jwt=fixture\x";

	/// A malformed URL refused from a flag, the env, or a file names its key and reason
	/// but none of the URL's secrets.
	fn assert_malformed_url_hidden(err: anyhow::Error, key: &str) {
		let err = format!("{err:#}");
		assert!(!err.contains("fixture"), "leaked: {err}");
		assert!(err.contains("invalid port number") && err.contains(key), "{err}");
	}

	#[test]
	fn malformed_url_flag_and_env_hide_secrets() {
		if !test_env::Env::default().set("MOQ_AUTH_URL", MALFORMED_URL).isolate() {
			return;
		}
		let err = Config::parse(["moq-relay"]).expect_err("a malformed env URL must not boot");
		assert_malformed_url_hidden(err, "--auth-url");
		let err =
			Config::parse(["moq-relay", "--auth-url", MALFORMED_URL]).expect_err("a malformed flag must not boot");
		assert_malformed_url_hidden(err, "--auth-url");
	}

	#[test]
	fn malformed_url_file_hides_secrets() {
		if !test_env::Env::without(&["MOQ_AUTH_URL"]).isolate() {
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("relay.toml");
		std::fs::write(&path, format!("[auth]\nurl = '{MALFORMED_URL}'\n")).unwrap();
		let err = Config::parse(["moq-relay", path.to_str().unwrap()]).expect_err("a malformed file URL must not boot");
		assert_malformed_url_hidden(err, "auth.url");
	}

	/// A released `--server-*` spelling stops the relay and names its replacement.
	///
	/// Booting anyway is the failure this replaced: those flags land on hidden
	/// fields nothing reads, so the relay would come up on the default bind with the
	/// deployment's certificate silently absent.
	#[test]
	fn released_listen_spellings_refuse_to_boot() {
		if !test_env::Env::without(&[
			"MOQ_LISTEN",
			"MOQ_SERVER_BIND",
			"MOQ_LISTEN_TLS_CERT",
			"MOQ_SERVER_TLS_CERT",
		])
		.isolate()
		{
			return;
		}

		let config = Cli::parse_from(&[
			std::ffi::OsStr::new("--server-bind"),
			std::ffi::OsStr::new("[::]:4443"),
			std::ffi::OsStr::new("--server-tls-cert"),
			std::ffi::OsStr::new("/tmp/cert.pem"),
			std::ffi::OsStr::new("--server-tls-key"),
			std::ffi::OsStr::new("/tmp/cert.key"),
		])
		.unwrap()
		.config;
		assert_eq!(config.listen.bind, None, "the released flag configures nothing");

		let err = config.resolve().expect_err("must refuse").to_string();
		for line in [
			"--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN",
			"--tls-cert / MOQ_SERVER_TLS_CERT -> --listen-tls-cert / MOQ_LISTEN_TLS_CERT",
			"--tls-key / MOQ_SERVER_TLS_KEY -> --listen-tls-key / MOQ_LISTEN_TLS_KEY",
		] {
			assert!(err.contains(line), "missing {line:?} from {err}");
		}
	}

	/// The relay's `[connect]` is only the dial template: a URL or tokens there are
	/// refused, a flag naming the `[cluster]` setting that replaces it and a file key as
	/// unknown. The rest of `[connect]` still resolves.
	#[test]
	fn connect_url_and_tokens_are_unknown() {
		if !test_env::Env::without(&["MOQ_CONNECT", "MOQ_CONNECT_TOKEN"]).isolate() {
			return;
		}
		let refusal = |argv: &[&str]| {
			Config::parse(argv.iter().copied())
				.and_then(Config::resolve)
				.expect_err("must refuse")
				.to_string()
		};
		let err = refusal(&["moq-relay", "--connect", "https://peer.example/"]);
		assert!(err.contains("--cluster-connect"), "{err}");
		let err = refusal(&["moq-relay", "--connect-token", "secret"]);
		assert!(err.contains("--cluster-token"), "{err}");

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("relay.toml");
		for section in [
			"[connect]\nurl = 'https://peer.example/'\n",
			"[connect]\ntokens = ['secret']\n",
		] {
			std::fs::write(&path, section).unwrap();
			let err = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()])
				.expect_err("must refuse")
				.to_string();
			assert!(err.contains("unknown field"), "{section}: {err}");
		}

		// A released `[client]` peer URL points at `[cluster]`, not at a `[connect]` key that is refused.
		for section in [
			"[client]\nconnect = 'https://peer.example/'\n",
			"[client]\nurl = 'https://peer.example/'\n",
		] {
			std::fs::write(&path, section).unwrap();
			let err = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()])
				.and_then(Config::resolve)
				.expect_err("must refuse")
				.to_string();
			assert!(
				err.contains("cluster.connect") && !err.contains("-> url"),
				"{section}: {err}"
			);
		}

		let rest = Config::parse([
			"moq-relay",
			"--connect-bind",
			"[::]:0",
			"--connect-timeout",
			"5s",
			"--connect-version",
			"moq-lite-05",
			"--connect-tls-root",
			"ca.pem",
		])
		.unwrap();
		rest.resolve().expect("the dial template's keys resolve");
	}

	/// `--help` offers the dial template's flags but no target to dial.
	#[test]
	fn help_omits_the_connect_target_flags() {
		let argv = [std::ffi::OsStr::new("--help")];
		let err = Cli::parse_from(&argv).unwrap_err();
		let help = moq_tokio::cli::answer(spec(), Cli::command(), &argv, err)
			.message()
			.to_string();
		assert!(help.contains("--connect-bind"), "{help}");
		assert!(
			!help.contains("--connect <") && !help.contains("--connect-token"),
			"{help}"
		);
	}

	/// A released config file is parsed where the tables used to live, so the relay
	/// can name `[quic]` instead of failing with `unknown field quic`, which is what
	/// `deny_unknown_fields` would say on its own.
	#[test]
	fn released_per_role_quic_tables_refuse_to_boot() {
		let toml = r#"
[server]
listen = "[::]:443"

[server.quic]
max_streams = 4096

[client.quic]
max_streams = 64
"#;
		let config: Config = toml::from_str(toml).expect("released config must still parse");
		assert_eq!(config.listen.bind, None, "the released table configures nothing");

		let err = config.resolve().expect_err("must refuse").to_string();
		assert!(err.contains("[server] -> [listen]"), "{err}");
		assert!(err.contains("listen -> bind"), "{err}");
		assert!(err.contains("[server.quic] -> [quic]"), "{err}");
		assert!(err.contains("[client.quic] -> [quic]"), "{err}");
		assert!(err.contains("both directions"), "{err}");
	}

	/// A 0.14 `[auth]` key is an unknown key like any other, never a tailored refusal.
	#[test]
	fn a_released_auth_key_is_an_unknown_key() {
		for key in ["key", "key_dir", "auth_api", "domains", "mtls_tier"] {
			toml::from_str::<Config>(&format!("[auth]\n{key} = \"x\"\n")).expect_err(key);
		}
		toml::from_str::<Config>("[auth.tls]\nroot = [\"ca.pem\"]\n").expect_err("tls");
	}

	#[test]
	fn auth_roots_merge_without_changing_mesh_roots() {
		if !test_env::Env::default().set("MOQ_AUTH_ROOT", "env.pem").isolate() {
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("relay.toml");
		std::fs::write(
			&path,
			"[auth]\nroot = ['file.pem']\n[connect.tls]\nroot = ['mesh.pem']\n",
		)
		.unwrap();
		let config = Config::parse(["moq-relay", path.to_str().unwrap()]).unwrap();
		assert_eq!(config.auth.root, vec![std::path::PathBuf::from("env.pem")]);
		assert_eq!(config.connect.tls.root, vec![std::path::PathBuf::from("mesh.pem")]);
		let config = Config::parse([
			"moq-relay",
			path.to_str().unwrap(),
			"--auth-root",
			"cli.pem",
			"--auth-root",
			"other.pem",
		])
		.unwrap();
		assert_eq!(
			config.auth.root,
			vec![
				std::path::PathBuf::from("cli.pem"),
				std::path::PathBuf::from("other.pem")
			]
		);
		assert_eq!(config.connect.tls.root, vec![std::path::PathBuf::from("mesh.pem")]);
	}

	/// A 0.14 auth variable or flag is unknown like any other: startup stops naming it,
	/// so a left-over `MOQ_AUTH_KEY` never boots a relay with its tokens ignored.
	#[test]
	fn a_released_auth_variable_and_flag_are_unknown() {
		if !test_env::Env::default().set("MOQ_AUTH_KEY", "root.jwk").isolate() {
			return;
		}
		let err = Config::parse(["moq-relay", "--auth-public", "anon"])
			.expect_err("must refuse")
			.to_string();
		assert!(err.contains("MOQ_AUTH_KEY"), "{err}");
	}

	#[test]
	fn a_released_auth_flag_is_unknown() {
		if !test_env::Env::without(&["MOQ_AUTH_KEY"]).isolate() {
			return;
		}
		let err = Config::parse(["moq-relay", "--auth-public", "anon", "--auth-key", "root.jwk"])
			.expect_err("must refuse")
			.to_string();
		assert!(err.contains("--auth-key"), "{err}");
	}

	/// A released flag and a released table are refused together, in one message.
	///
	/// The flag lands on a hidden field the merge's TOML round-trip drops, so a
	/// check that only reads the merged config would boot on the default bind. The
	/// table is only visible after the merge. Reporting them separately would make
	/// the operator fix one, rerun, and hit the other.
	#[test]
	fn released_spellings_refuse_across_the_merge() {
		if !test_env::Env::without(&["MOQ_LISTEN", "MOQ_SERVER_BIND"]).isolate() {
			return;
		}

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("released-quic-table.toml");
		std::fs::write(&path, "[server.quic]\nmax_streams = 4096\n").unwrap();

		let err = Config::parse([
			std::ffi::OsString::from("moq-relay"),
			std::ffi::OsString::from("--server-bind"),
			std::ffi::OsString::from("[::]:4443"),
			std::ffi::OsString::from(&path),
		])
		.expect_err("must refuse")
		.to_string();
		assert!(
			err.contains("--server-bind / MOQ_SERVER_BIND -> --listen / MOQ_LISTEN"),
			"{err}"
		);
		assert!(err.contains("[server.quic] -> [quic]"), "{err}");
	}

	/// Settings that span sections are refused together at resolve, naming what is missing.
	#[test]
	fn cross_section_settings_are_refused() {
		let refuse = |body: &str, needle: &str| {
			let config: Config = toml::from_str(body).expect("parse");
			let err = config.resolve().expect_err(body).to_string();
			assert!(err.contains(needle), "{body}: {err}");
		};
		let resolve = |body: &str| {
			let config: Config = toml::from_str(body).expect("parse");
			config.resolve().unwrap_or_else(|err| panic!("{body}: {err}"));
		};

		refuse("[runtime]\npin = true\n", "runtime.pin requires QUIC workers");
		refuse(
			"[runtime]\nworkers = \"shared\"\npin = true\n",
			"runtime.pin requires QUIC workers",
		);
		resolve("[runtime]\nworkers = \"auto\"\npin = true\n");
		refuse(
			"[listen]\nbind = \"127.0.0.1:0\"\n[runtime]\nio_uring = true\n",
			"runtime.io_uring requires QUIC workers",
		);

		for mode in ["off", "aggregate"] {
			refuse(&format!("[stats]\nenabled = true\nmode = '{mode}'"), "--stats-enabled");
			refuse(&format!("[stats]\nroots = true\nmode = '{mode}'"), "--stats-roots");
		}
		resolve("[stats]\nmode = 'full'\nenabled = true\nroots = true");
		// Any way of joining a cluster makes the stats node required.
		for cluster in [
			"[cluster]\nnode = \"https://a.example\"\n",
			"[cluster]\nconnect = [\"https://b.example\"]\n",
			"[cluster.api]\nurl = \"https://api.example/peers\"\n",
		] {
			resolve(&format!("[stats]\nmode = 'aggregate'\n{cluster}"));
			refuse(&format!("[stats]\nmode = 'full'\n{cluster}"), "--stats-node");
			refuse(&format!("[stats]\nenabled = true\n{cluster}"), "--stats-node");
			resolve(&format!("[stats]\nenabled = true\nnode = \"a\"\n{cluster}"));
			refuse(
				&format!("[stats]\nenabled = true\nnode = \"\"\n{cluster}"),
				"--stats-node",
			);
			// A malformed node was set, so the error names it rather than the missing flag.
			refuse(
				&format!("[stats]\nenabled = true\nnode = \"a//b\"\n{cluster}"),
				"invalid stats.node",
			);
			resolve(cluster);
		}
		resolve("[stats]\nenabled = true\n");
		refuse(
			"[stats]\nenabled = true\nprefix = \".stats*\"\n",
			"invalid stats.prefix",
		);
		refuse("[stats]\nroots = true\n", "--stats-roots requires --stats-enabled");
		resolve("[stats]\nenabled = true\nroots = true\n");

		// A setting only a dialed peer or API reads is refused with none to read it.
		refuse(
			"[cluster.api]\nroot = [\"api.pem\"]\n",
			"--cluster-api-root requires --cluster-api-url",
		);
		resolve("[cluster.api]\nurl = \"https://api.example/peers\"\nroot = [\"api.pem\"]\n");
		for alone in [
			"[cluster]\ntoken = \"cluster.jwt\"\n",
			"[cluster]\nnode = \"https://a.example\"\nconnect = [\"https://a.example\"]\ntoken = \"cluster.jwt\"\n",
			"[cluster]\ntoken = \"cluster.jwt\"\n[cluster.lan]\nenabled = true\n",
		] {
			refuse(alone, "--cluster-token requires a peer to dial");
		}
		for peers in [
			"connect = [\"https://b.example\"]\n",
			"api.url = \"https://api.example/peers\"\n",
		] {
			resolve(&format!("[cluster]\ntoken = \"cluster.jwt\"\n{peers}"));
		}

		// Embedders build a cluster without resolving, so it refuses the same.
		let cluster: cluster::Config = toml::from_str("node = \"https://a.example\"\n").expect("parse");
		let stats: crate::stats::Config = toml::from_str("enabled = true\n").expect("parse");
		let err = cluster::Cluster::new(cluster::Options::new(cluster).with_stats(stats))
			.err()
			.expect("an unnamed clustered stats node must be refused")
			.to_string();
		assert!(err.contains("--stats-node"), "{err}");

		// Cluster dials leave from the QUIC listener, so a dial bind beside one is refused.
		for peers in [
			"[cluster]\nconnect = [\"https://b.example\"]\n",
			"[cluster.api]\nurl = \"https://api.example/peers\"\n",
		] {
			refuse(
				&format!("{peers}[connect]\nbind = \"0.0.0.0:0\"\n"),
				"connect.bind does not apply to cluster dials",
			);
			resolve(peers);
			// A stream-only relay has no QUIC listener, so its dials bind their own socket.
			resolve(&format!(
				"[listen.tcp]\nbind = \"127.0.0.1:0\"\n{peers}[connect]\nbind = \"0.0.0.0:0\"\n"
			));
		}

		// A cluster listener admitting clients without a certificate is refused.
		refuse(
			"[cluster.listen]\nbind = \"127.0.0.1:0\"\ncert = \"c.pem\"\nkey = \"k.pem\"\n",
			"needs --cluster-listen-root",
		);

		// The io_uring workers need an explicit bind, whatever the build.
		refuse(
			"[runtime]\nworkers = 1\nio_uring = true\n",
			"runtime.io_uring requires listen.bind",
		);

		// A stand-in with no relay to hand over to would leave the old one serving.
		refuse(
			"[handoff]\nsupervise = true\n",
			"handoff.supervise needs handoff.socket",
		);
		#[cfg(target_os = "linux")]
		{
			// The QUIC port is handed on as a worker group, which the shared listener is not.
			let quic = "[listen]\nbind = \"127.0.0.1:0\"\n";
			let handoff = "[handoff]\nsocket = \"/run/moq-relay/handoff.sock\"\nsupervise = true\n";
			let shared = "[runtime]\nworkers = \"shared\"\n";
			refuse(
				&format!("{quic}{shared}{handoff}"),
				"handoff.socket requires QUIC workers",
			);
			refuse(&format!("{quic}{handoff}"), "handoff.socket requires QUIC workers");
			resolve(&format!("{quic}[runtime]\nworkers = \"auto\"\n{handoff}"));
			resolve(&format!("{quic}[runtime]\nworkers = 1\n{handoff}"));
			// With no QUIC listener there is no group to hand on.
			resolve(&format!("[listen.tcp]\nbind = \"127.0.0.1:0\"\n{handoff}"));
			// Static and API peers dial from the QUIC port, which is handed on.
			let workers = format!("{quic}[runtime]\nworkers = 1\n{handoff}");
			for peers in [
				"[cluster]\nconnect = [\"https://b.example\"]\n",
				"[cluster.api]\nurl = \"https://api.example/peers\"\n",
			] {
				resolve(&format!("{workers}{peers}"));
				// On the io_uring workers they dial from one socket of their own, which on a
				// fixed port a successor could not bind beside its predecessor.
				#[cfg(uring)]
				{
					let uring = format!("{quic}[runtime]\nworkers = 1\nio_uring = true\n{handoff}");
					refuse(
						&format!("{uring}{peers}[connect]\nbind = \"0.0.0.0:4444\"\n"),
						"cannot hand on the cluster's dial socket",
					);
					resolve(&format!("{uring}{peers}[connect]\nbind = \"0.0.0.0:0\"\n"));
				}
			}
			let quic = workers;
			// A list naming only this relay dials nothing.
			resolve(&format!(
				"{quic}[cluster]\nnode = \"https://a.example\"\nconnect = [\"https://a.example\"]\n[connect]\nbind = \"0.0.0.0:4444\"\n"
			));
			// The cluster listener's socket is in no handed-on group.
			refuse(
				&format!(
					"{quic}[cluster.listen]\nbind = \"127.0.0.1:0\"\ncert = \"c.pem\"\nkey = \"k.pem\"\nroot = \"ca.pem\"\n"
				),
				"cannot hand on --cluster-listen's socket",
			);
		}
		#[cfg(not(target_os = "linux"))]
		refuse(
			"[handoff]\nsocket = \"/run/moq-relay/handoff.sock\"\n",
			"handoff.socket is Linux-only",
		);
	}

	/// Unset workers stay shared, `auto` settles on what this relay can serve, and a
	/// count is never replaced.
	#[test]
	fn auto_workers_settle_on_what_the_relay_serves() {
		use crate::runtime::Workers;

		let workers = |body: &str| {
			let config: Config = toml::from_str(body).expect("parse");
			config
				.resolve()
				.unwrap_or_else(|err| panic!("{body}: {err}"))
				.runtime
				.workers
		};
		let auto = "[runtime]\nworkers = \"auto\"\n";
		let one = Workers::Count(std::num::NonZeroU16::MIN);
		for quic in ["", "[listen]\nbind = \"127.0.0.1:0\"\n"] {
			assert_eq!(workers(quic), Workers::Shared);
			assert_eq!(workers(&format!("{quic}{auto}")), Workers::Auto);
		}
		for unserved in [
			"[listen.tcp]\nbind = \"127.0.0.1:0\"\n",
			"[listen]\nbind = \"127.0.0.1:0\"\nlb.id = \"ab\"\n",
		] {
			assert_eq!(workers(unserved), Workers::Shared, "{unserved}");
			assert_eq!(workers(&format!("{unserved}{auto}")), Workers::Shared, "{unserved}");
			assert_eq!(
				workers(&format!("{unserved}[runtime]\nworkers = 1\n")),
				one,
				"{unserved}"
			);
		}
		// io_uring takes `auto`, and is never quietly moved off it.
		#[cfg(uring)]
		{
			let uring = format!("[listen]\nbind = \"127.0.0.1:0\"\n{auto}io_uring = true\n");
			assert_eq!(workers(&uring), Workers::Auto);
		}
	}

	/// LAN discovery needs a QUIC port and an identity to advertise.
	#[cfg(unix)]
	#[test]
	fn lan_discovery_needs_something_to_advertise() {
		let refuse = |body: &str, needle: &str| {
			let config: Config = toml::from_str(body).expect("parse");
			let err = config.resolve().expect_err(body).to_string();
			assert!(err.contains(needle), "{body}: {err}");
		};
		let node = "[cluster]\nnode = \"https://a.example\"\n[cluster.lan]\nenabled = true\n";
		refuse(
			&format!("{node}[listen.unix]\nbind = \"relay.sock\"\n"),
			"needs a QUIC listener",
		);
		refuse("[cluster.lan]\nenabled = true\n", "--cluster-node");
		let workers = format!("{node}[listen.unix]\nbind = \"relay.sock\"\n[runtime]\nworkers = 1\n");
		let config: Config = toml::from_str(&workers).expect("parse");
		config.resolve().expect("workers serve QUIC on the default address");
		let config: Config = toml::from_str(node).expect("parse");
		config.resolve().expect("a node URL and the default QUIC listener");

		// A resolver may serve the dialed name with another certificate, so the
		// generated one is not pinned and the node URL is needed again.
		let generated = "[listen.tls]\ngenerate = [\"localhost\"]\n[cluster.lan]\nenabled = true\n";
		let mut config: Config = toml::from_str(generated).expect("parse");
		assert!(config.pins_lan_fingerprint());
		config.clone().resolve().expect("a generated certificate to pin");
		config.listen.tls.resolver = Some(Arc::new(rustls::server::ResolvesServerCertUsingSni::new()));
		assert!(!config.pins_lan_fingerprint());
		let err = config.resolve().expect_err("nothing to pin").to_string();
		assert!(err.contains("--cluster-node"), "{err}");
	}

	/// The canonical top-level table, which is what the demo configs use.
	#[test]
	fn the_shared_quic_table_applies() {
		let config: Config = toml::from_str("[quic]\nmax_streams = 128\n").expect("parse");
		let config = config.resolve().expect("current spellings");
		assert_eq!(config.quic.max_streams, Some(128));
	}

	/// Real relay examples, packaging and test fixtures use the same loader as an embedding CLI.
	#[test]
	fn repository_configs_load() {
		let manifest =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
		// Only repository inputs belong here; installed clients and build output below
		// test/ can contain unrelated TOML. Git's tracked list also includes new fixtures.
		// Each glob names its files from this crate, so sh/rs/reads.sh finds the read
		// and a new fixture selects this test.
		for area in [
			"../../demo/relay/**/*.toml",
			"../../packaging/**/*.toml",
			"../../test/**/*.toml",
		] {
			let tracked = std::process::Command::new("git")
				.args(["ls-files", "-z", "--", &format!(":(glob){area}")])
				.current_dir(&manifest)
				.output()
				.expect("list repository fixtures");
			assert!(tracked.status.success());
			let tracked = String::from_utf8(tracked.stdout).unwrap();
			let mut checked = 0;
			// test/mesh-replay/ holds mesh topologies and event scripts, not relay configs; the
			// replay writes each relay's config at run time. test/audio-quality/profiles/ holds
			// moq-shaper profiles.
			for name in tracked.split('\0').filter(|name| {
				!name.is_empty()
					&& !name.contains("/test/mesh-replay/")
					&& !name.contains("/test/audio-quality/profiles/")
			}) {
				let path = manifest.join(name);
				if matches!(
					path.file_name().and_then(|name| name.to_str()),
					// `cases.toml` holds test/quic-interop's expected results.
					Some("Cargo.toml" | "rust-toolchain.toml" | "bunfig.toml" | "cases.toml")
				) {
					continue;
				}
				let result = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()]);
				if path.file_name().unwrap() == "smoke-patterns.toml" {
					let error = result.expect_err("the published pattern fixture must be refused");
					assert!(error.to_string().contains("wildcard"), "{}: {error}", path.display());
				} else {
					result.unwrap_or_else(|error| panic!("{}: {error}", path.display()));
				}
				checked += 1;
			}
			assert!(checked > 0, "no relay fixtures found in {area}");
		}
	}

	/// Stats enabled from the CLI alone build at the producer's default interval:
	/// the parser fills a field it skips with its type's zero, not `Default`.
	#[tokio::test]
	async fn cli_stats_build_without_an_interval() {
		if !test_env::Env::without(&["MOQ_STATS_ENABLED", "MOQ_STATS_INTERVAL"]).isolate() {
			return;
		}

		let args = [
			std::ffi::OsString::from("moq-relay"),
			std::ffi::OsString::from("--stats-enabled"),
		];
		let config = Config::parse(args).expect("config load");
		assert!(config.stats.enabled);
		let _ = cluster::Cluster::new(cluster::Options::default().with_stats(config.stats)).expect("stats build");
	}

	/// `cache.duration` is an `Option<Duration>` behind plain `humantime_serde`
	/// (not `humantime_serde::option`), so pin both directions including the
	/// `None` serialize path, which `provenance_merge_table` never exercises.
	#[test]
	fn cache_duration_serde_round_trip() {
		let set: cache::Config = toml::from_str(r#"duration = "30s""#).expect("deserialize Some");
		assert_eq!(set.duration, Some(std::time::Duration::from_secs(30).into()));

		let unset: cache::Config = toml::from_str("").expect("deserialize absent");
		assert_eq!(unset.duration, None);

		let encoded = toml::to_string(&set).expect("serialize Some");
		let decoded: cache::Config = toml::from_str(&encoded).expect("re-deserialize");
		assert_eq!(decoded.duration, set.duration, "round trip must preserve the duration");

		toml::to_string(&unset).expect("serialize None");
	}

	/// Help and version come back as answers, not failures, and parsing them never exits.
	#[test]
	fn help_and_version_are_answers() {
		for flag in ["--help", "-h", "--version", "-V"] {
			match Config::parse_and_merge(["moq-relay", flag]) {
				Ok(Parsed::Answer(answer)) => assert!(!answer.trim().is_empty(), "{flag} rendered nothing"),
				Ok(Parsed::Run(_)) => panic!("{flag} ran the relay"),
				Err(err) => panic!("{flag} was treated as a failure: {err}"),
			}
		}
	}

	/// An embedder can flatten the relay's whole flag surface into its own CLI.
	///
	/// This is the reason [`Config`] derives `Args` rather than `Cli`: a `Cli`
	/// cannot be flattened, so declaring the program-level parts on it would force
	/// every embedder to re-declare the relay's flags and drift on each one added
	/// here.
	#[test]
	fn the_config_can_be_embedded() {
		/// A stand-in for an embedder's command line: the relay's flags plus one of
		/// its own.
		#[derive(usage_rs::Cli, Clone, Debug)]
		#[usage(unknown_flags = "error", args_override_self = false)]
		#[usage(name = "embedder", version = "0")]
		#[usage(settings)]
		struct Embedder {
			#[usage(flatten)]
			relay: Config,

			#[usage(long = "embedder-only")]
			own: Option<String>,
		}

		if !test_env::Env::without(&["MOQ_LISTEN", "MOQ_SERVER_BIND"]).isolate() {
			return;
		}

		// One argv carries both surfaces, which is the whole point: the embedder does
		// not have to split the relay's flags out of its own.
		let parsed = Embedder::parse_from(&[
			std::ffi::OsStr::new("--listen"),
			std::ffi::OsStr::new("[::]:4443"),
			std::ffi::OsStr::new("--embedder-only"),
			std::ffi::OsStr::new("mine"),
		])
		.expect("the relay's flags parse inside an embedder's CLI");

		assert_eq!(parsed.own.as_deref(), Some("mine"));
		assert_eq!(
			parsed.relay.listen.bind.map(|bind| bind.to_string()),
			Some("[::]:4443".to_string()),
			"the flattened relay config received its own flag"
		);
	}

	/// `--help` describes the program, not the type that happens to declare it.
	///
	/// Usage renders a `Cli`'s doc comment as the about text, so a doc comment
	/// written for developers is printed to users verbatim -- rustdoc link syntax
	/// and all. Splitting `Config` out put a private wrapper in that position and
	/// leaked its implementation notes into `moq-relay --help`; this pins the
	/// description so the next edit there cannot.
	#[test]
	fn the_help_description_is_written_for_users() {
		let root = Cli::spec().root;
		// What `--help` actually prints: usage renders `long_about.or(about)`, and a
		// doc comment with a second paragraph fills `long_about` with the whole thing.
		// Asserting on `about` alone would pass while the extra paragraphs leaked.
		let shown = root.long_about.or(root.about).expect("the CLI describes itself");

		assert_eq!(
			shown,
			"Top-level relay configuration, loadable from CLI arguments, environment variables, or a TOML file."
		);
		// The tell that a developer-facing doc comment reached this surface.
		for leak in ["[`", "implementation detail"] {
			assert!(
				!shown.contains(leak),
				"{leak:?} leaked into the help description: {shown}"
			);
		}
	}

	/// The relay refuses to start on a `MOQ_*` variable it doesn't read, so a stale
	/// name in the NixOS module would stop every NixOS relay; catch it here first.
	#[test]
	fn the_nixos_module_sets_only_known_variables() {
		let path =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("../../nix/modules/moq-relay.nix");
		let module = std::fs::read_to_string(&path).unwrap();
		let registry = crate::settings();

		let mut unknown = Vec::new();
		for (start, _) in module.match_indices("MOQ_") {
			let rest = &module[start..];
			let end = rest
				.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
				.unwrap_or(rest.len());
			let name = &rest[..end];
			let known = registry
				.props
				.iter()
				.any(|prop| prop.deprecated.is_none() && prop.envs.contains(&name));
			if !known {
				unknown.push(name);
			}
		}
		assert!(
			unknown.is_empty(),
			"{} sets variables moq-relay doesn't read: {unknown:?}",
			path.display()
		);
	}

	/// A `MOQ_*` variable the relay does not read is refused, naming it, while a
	/// declared one beside it is not.
	#[test]
	fn unknown_env_is_refused() {
		let env = test_env::Env::default()
			.set("MOQ_LISTEN_TLS_CRET", "cert.pem")
			.set("MOQ_CLUSTER_MAX_HOPS", "3");
		if !env.isolate() {
			return;
		}
		let error = Config::parse(["moq-relay"]).unwrap_err().to_string();
		assert!(error.contains("MOQ_LISTEN_TLS_CRET"), "{error}");
		assert!(!error.contains("MOQ_CLUSTER_MAX_HOPS"), "{error}");
	}

	/// An embedder can merge its relay fragment without parsing the binary CLI again.
	#[test]
	fn merge_into_relay_fragment() {
		if !test_env::Env::without(&["MOQ_CLUSTER_MAX_HOPS"]).isolate() {
			return;
		}
		let (parsed, cli) =
			Cli::parse_from_with_settings(&[std::ffi::OsStr::new("--cluster-max-hops"), std::ffi::OsStr::new("9")])
				.unwrap();
		let file = toml::from_str::<toml::Value>("[cluster]\nmax_hops = 7\n").unwrap();
		let source = moq_tokio::cli::FileSource {
			path: std::path::Path::new("relay.toml"),
			value: &file,
		};
		let mut config = parsed.config;
		config
			.merge_into(&cli, &usage_rs::config::EnvLayer::from_process(), Some(source))
			.unwrap();
		assert_eq!(config.cluster.max_hops, Some(9));
		assert_eq!(config.source("cluster.max_hops"), Some("--cluster-max-hops"));
	}

	/// `Config::load` traces the whole config, and embedders may format it: neither the
	/// resolved-value provenance nor any URL field may print a credential.
	#[test]
	fn debug_redacts_secrets() {
		if !test_env::Env::without(&["MOQ_CLUSTER_CONNECT", "MOQ_CLUSTER_API_URL", "MOQ_AUTH_URL"]).isolate() {
			return;
		}
		let config = Config::parse([
			"moq-relay",
			"--cluster-connect=https://peer.example/?jwt=SECRET1",
			"--cluster-api-url=https://user:SECRET2@api.example/peers?jwt=SECRET3",
			"--auth-url=https://auth:SECRET4@auth.example/",
		])
		.unwrap();
		let debug = format!("{config:?}");
		assert!(!debug.contains("SECRET"), "Debug must not leak a credential: {debug}");
		for host in ["peer.example", "api.example", "auth.example"] {
			assert!(debug.contains(host), "Debug keeps the address {host}: {debug}");
		}
		assert_eq!(config.source("auth.url"), Some("--auth-url"));
	}

	#[test]
	fn any_client_cert_needs_embedded_admission() {
		let mut config = Config::default();
		config.listen.tls.any_client_cert = true;
		assert!(config.clone().resolve().is_ok());
		config.auth.url = Some("http://localhost/".parse().unwrap());
		assert!(config.resolve().is_err());
	}

	/// Merging a file keeps the TLS settings an embedder set programmatically, which
	/// the file's TOML round trip would otherwise reset.
	#[test]
	fn merging_a_file_keeps_programmatic_tls() {
		if !test_env::Env::without(&["MOQ_CLUSTER_MAX_HOPS"]).isolate() {
			return;
		}
		let (parsed, cli) = Cli::parse_from_with_settings(&[] as &[&std::ffi::OsStr]).unwrap();
		let identity = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
		let reload = moq_tokio::tls::ReloadTrigger::default();
		let resolver: Arc<dyn rustls::server::ResolvesServerCert> =
			Arc::new(rustls::server::ResolvesServerCertUsingSni::new());
		let mut config = parsed.config;
		let new_provider = || Arc::new(rind_rustls::default_provider());
		let providers = [new_provider(), new_provider(), new_provider(), new_provider()];
		let [listen, connect, https, cluster] = providers.clone();
		config.listen.tls.provider = Some(listen);
		config.connect.tls.provider = Some(connect);
		config.web.https.provider = Some(https);
		config.cluster.listen.provider = Some(cluster);
		config.listen.tls.identity = Some(identity.clone());
		config.listen.tls.reload = Some(reload.clone());
		let outbound = moq_tokio::tls::Identity::generate(["peer.test"]).unwrap();
		config.connect.tls.identity = Some(outbound.clone());
		config.connect.tls.reload = Some(reload.clone());
		config.listen.tls.any_client_cert = true;
		config.listen.tls.require = true;
		config.listen.tls.resolver = Some(resolver.clone());
		config.web.https.resolver = Some(resolver.clone());
		config.web.https.acme_tls_alpn01 = true;

		let file = toml::from_str::<toml::Value>("[cluster]\nmax_hops = 7\n").unwrap();
		let source = moq_tokio::cli::FileSource {
			path: std::path::Path::new("relay.toml"),
			value: &file,
		};
		config
			.merge_into(&cli, &usage_rs::config::EnvLayer::from_process(), Some(source))
			.unwrap();
		assert_eq!(config.cluster.max_hops, Some(7), "the file was merged");

		let kept = [
			config.listen.tls.provider.as_ref(),
			config.connect.tls.provider.as_ref(),
			config.web.https.provider.as_ref(),
			config.cluster.listen.provider.as_ref(),
		];
		for (kept, original) in kept.into_iter().zip(providers) {
			assert!(Arc::ptr_eq(kept.unwrap(), &original));
		}
		let tls = &config.listen.tls;
		assert_eq!(
			tls.identity.as_ref().map(|identity| identity.fingerprint()),
			Some(identity.fingerprint())
		);
		assert!(tls.any_client_cert);
		assert!(tls.require);
		assert!(tls.resolver.as_ref().is_some_and(|kept| Arc::ptr_eq(kept, &resolver)));
		let https = config.web.https.resolver.as_ref();
		assert!(https.is_some_and(|kept| Arc::ptr_eq(kept, &resolver)));
		assert!(config.web.https.acme_tls_alpn01);
		assert!(config.listen.tls.reload.is_some());
		assert!(config.connect.tls.reload.is_some());
		let connect = config.connect.tls.identity.as_ref();
		assert_eq!(
			connect.map(|identity| identity.fingerprint()),
			Some(outbound.fingerprint())
		);
	}

	/// Merging a file keeps every other setting an embedder set in code, including a custom
	/// congestion controller (which has no TOML form), unless the file names its own.
	#[test]
	fn merging_a_file_keeps_programmatic_settings() {
		if !test_env::Env::without(&["MOQ_QUIC_CONGESTION_CONTROL"]).isolate() {
			return;
		}
		let (parsed, cli) = Cli::parse_from_with_settings(&[] as &[&std::ffi::OsStr]).unwrap();
		let custom: Arc<dyn kongest::Factory + Send + Sync> = Arc::new(kongest::Unlimited);
		let mut config = parsed.config;
		config.listen.implementation = Some("listener/1".into());
		config.stats.registry.tracks = true;
		config.stats.observer = Some(moq_stats::produce::Observer::new(|_| {}));
		config.connect.implementation = Some("dialer/2".into());
		config.connect.backoff.healthy = Some(std::time::Duration::from_secs(7).into());
		config.quic.congestion_control = Some(moq_tokio::quic::CongestionControl::Custom(custom.clone()));
		#[cfg(feature = "test-support")]
		{
			config.listen.decline_solicit = true;
			config.connect.decline_solicit = true;
		}

		let merge = |config: &mut Config, body: &str| {
			let file = toml::from_str::<toml::Value>(body).unwrap();
			let source = moq_tokio::cli::FileSource {
				path: std::path::Path::new("relay.toml"),
				value: &file,
			};
			config.merge_into(&cli, &usage_rs::config::EnvLayer::from_process(), Some(source))
		};

		let mut kept = config.clone();
		merge(&mut kept, "[cluster]\nmax_hops = 7\n").unwrap();
		assert_eq!(kept.cluster.max_hops, Some(7), "the file was merged");
		assert_eq!(kept.listen.implementation.as_deref(), Some("listener/1"));
		assert!(kept.stats.registry.tracks);
		assert!(kept.stats.observer.is_some(), "the observer survives a TOML merge");
		assert_eq!(kept.connect.implementation.as_deref(), Some("dialer/2"));
		assert_eq!(
			kept.connect.backoff.healthy,
			Some(std::time::Duration::from_secs(7).into())
		);
		assert!(matches!(
			&kept.quic.congestion_control,
			Some(moq_tokio::quic::CongestionControl::Custom(kept)) if Arc::ptr_eq(kept, &custom)
		));
		#[cfg(feature = "test-support")]
		assert!(kept.listen.decline_solicit && kept.connect.decline_solicit);

		// A controller the file names replaces the custom one.
		merge(&mut config, "[quic]\ncongestion_control = \"cubic\"\n").unwrap();
		assert_eq!(
			config.quic.congestion_control,
			Some(moq_tokio::quic::CongestionControl::Cubic)
		);
	}

	#[test]
	fn stats_observer_requires_full_mode() {
		for mode in [crate::stats::Mode::Off, crate::stats::Mode::Aggregate] {
			let config = crate::stats::Config {
				mode: Some(mode),
				observer: Some(moq_stats::produce::Observer::new(|_| {})),
				..Default::default()
			};
			let error = config.check(&Default::default()).expect_err("unsupported mode");
			assert!(error.to_string().contains("stats.observer"), "{error}");

			let config = crate::stats::Config {
				mode: Some(mode),
				observer: Some(moq_stats::produce::Observer::new(|_| {})),
				..Default::default()
			};
			let error = config
				.build(moq_tokio::origin::spawn())
				.err()
				.expect("unsupported mode");
			assert!(error.to_string().contains("stats.observer"), "{error}");
		}
	}

	/// One source a merged setting is read from, and what it must end up as.
	struct Case {
		name: &'static str,
		toml: &'static str,
		cli: &'static [&'static str],
		key: &'static str,
		check: fn(&Config),
		source: &'static str,
	}

	/// The variables a provenance case's setting could also be read from.
	const PROVENANCE_ENV: &[&str] = &[
		"MOQ_STATS_MODE",
		"MOQ_STATS_ENABLED",
		"MOQ_STATS_PREFIX",
		"MOQ_LISTEN_VERSION",
		"MOQ_LISTEN_TLS_GENERATE",
		"MOQ_RUNTIME_PIN",
		"MOQ_CACHE_DURATION",
		"MOQ_CONNECT_TIMEOUT",
		"MOQ_CLUSTER_TIER",
		"MOQ_CLUSTER_MAX_HOPS",
		"MOQ_QUIC_RECEIVE_WINDOW",
		"MOQ_CONNECT_TLS_SYSTEM_ROOTS",
		"MOQ_QUIC_CONGESTION_CONTROL",
		"MOQ_QUIC_QLOG",
		"MOQ_WEB_HTTPS_CERT",
		"MOQ_WEB_HTTPS_KEY",
		"MOQ_AUTH_URL",
		"MOQ_INTERNAL_LISTEN",
		"MOQ_LISTEN_PREFERRED_V4",
		"MOQ_LISTEN_UNIX_BIND",
		"MOQ_LISTEN_UNIX_ALLOW_UID",
		"MOQ_CLUSTER_LAN",
		"MOQ_CLUSTER_LAN_APP",
	];

	/// Merge each case's file and flags, then check the value and the source it names.
	fn check_provenance(cases: &[Case]) {
		let dir = tempfile::tempdir().unwrap();

		for case in cases {
			let path = dir.path().join(format!("{}.toml", case.name));
			std::fs::write(&path, case.toml).unwrap();
			let mut args = vec![std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
			args.extend(case.cli.iter().map(std::ffi::OsString::from));
			let config = Config::parse(args).unwrap_or_else(|err| panic!("{}: {err}", case.name));
			(case.check)(&config);
			let source = config
				.source(case.key)
				.unwrap_or_else(|| panic!("{}: missing origin", case.name));
			assert!(
				source.contains(case.source),
				"{}: origin {source:?} should name {:?}",
				case.name,
				case.source
			);
		}
	}

	/// Presence comes from the source, never from whether a standing value looks empty.
	#[test]
	fn provenance_merge_table() {
		if !test_env::Env::without(PROVENANCE_ENV).isolate() {
			return;
		}
		check_provenance(&[
			Case {
				name: "empty-list-from-file",
				toml: "[listen]\nversion = []\n",
				cli: &[],
				key: "listen.version",
				check: |config| assert!(config.listen.version.is_empty(), "file empty list must survive"),
				source: "version",
			},
			Case {
				name: "explicit-off",
				toml: "[stats]\nmode = 'full'\n",
				cli: &["--stats-mode=off"],
				key: "stats.mode",
				check: |config| assert_eq!(config.stats.mode, Some(crate::stats::Mode::Off)),
				source: "--stats-mode",
			},
			Case {
				name: "false-bool-from-file",
				toml: "[stats]\nenabled = false\n",
				cli: &[],
				key: "stats.enabled",
				check: |config| assert!(!config.stats.enabled),
				source: "enabled",
			},
			Case {
				name: "declared-default-true-false-from-file",
				toml: "[web]\nws = false\n",
				cli: &[],
				key: "web.ws",
				check: |config| assert!(!config.web.ws, "file false must beat a declared true default"),
				source: "ws",
			},
			Case {
				name: "optional-with-default-from-file",
				toml: "[stats]\nprefix = \".custom\"\n",
				cli: &[],
				key: "stats.prefix",
				check: |config| assert_eq!(config.stats.prefix, ".custom"),
				source: "prefix",
			},
			Case {
				name: "nested-flatten-from-file",
				toml: "[listen.tls]\ngenerate = [\"localhost\"]\n",
				cli: &[],
				key: "listen.tls.generate",
				check: |config| {
					assert_eq!(config.listen.tls.generate, vec!["localhost".to_string()]);
				},
				source: "generate",
			},
			// One row per value shape a file can carry past an absent flag.
			Case {
				name: "duration-from-file",
				toml: "[cache]\nduration = \"30s\"\n",
				cli: &[],
				key: "cache.duration",
				check: |config| assert_eq!(config.cache.duration, Some(std::time::Duration::from_secs(30).into())),
				source: "duration",
			},
			Case {
				name: "flattened-duration-from-file",
				toml: "[connect]\ntimeout = \"2m\"\n",
				cli: &[],
				key: "connect.timeout",
				check: |config| assert_eq!(config.connect.timeout, Some(std::time::Duration::from_secs(120).into())),
				source: "timeout",
			},
			Case {
				name: "optional-string-from-file",
				toml: "[cluster]\ntier = \"region\"\n",
				cli: &[],
				key: "cluster.tier",
				check: |config| assert_eq!(config.cluster.tier.as_deref(), Some("region")),
				source: "tier",
			},
			Case {
				name: "hop-limit-from-file",
				toml: "[cluster]\nmax_hops = 8\n",
				cli: &[],
				key: "cluster.max_hops",
				check: |config| assert_eq!(config.cluster.max_hops, Some(8)),
				source: "max_hops",
			},
			Case {
				name: "flattened-optional-int-from-file",
				toml: "[quic]\nreceive_window = 67108864\n",
				cli: &[],
				key: "quic.receive_window",
				check: |config| assert_eq!(config.quic.receive_window, Some(67108864)),
				source: "receive_window",
			},
			Case {
				name: "optional-bool-from-file",
				toml: "[connect.tls]\nsystem_roots = true\n",
				cli: &[],
				key: "connect.tls.system_roots",
				check: |config| assert_eq!(config.connect.tls.system_roots, Some(true)),
				source: "system_roots",
			},
			Case {
				name: "enum-from-file",
				toml: "[quic]\ncongestion_control = \"cubic\"\n",
				cli: &[],
				key: "quic.congestion_control",
				check: |config| {
					assert_eq!(
						config.quic.congestion_control,
						Some(moq_tokio::quic::CongestionControl::Cubic)
					)
				},
				source: "congestion_control",
			},
			Case {
				name: "path-from-file",
				toml: "[quic]\nqlog = \"/tmp/moq-qlog\"\n",
				cli: &[],
				key: "quic.qlog",
				check: |config| assert_eq!(config.quic.qlog.as_deref(), Some(std::path::Path::new("/tmp/moq-qlog"))),
				source: "qlog",
			},
			Case {
				name: "path-list-from-file",
				toml: "[web.https]\ncert = [\"a.pem\", \"b.pem\"]\nkey = [\"a.key\", \"b.key\"]\n",
				cli: &[],
				key: "web.https.cert",
				check: |config| {
					assert_eq!(
						config.web.https.cert,
						vec![std::path::PathBuf::from("a.pem"), std::path::PathBuf::from("b.pem")]
					)
				},
				source: "cert",
			},
			Case {
				name: "url-from-file",
				toml: "[auth]\nurl = \"https://auth.example.com/\"\n",
				cli: &[],
				key: "auth.url",
				check: |config| {
					assert_eq!(
						config.auth.url.as_ref().map(url::Url::as_str),
						Some("https://auth.example.com/")
					)
				},
				source: "url",
			},
			Case {
				name: "socket-addr-from-file",
				toml: "[internal]\nlisten = \"127.0.0.1:9101\"\n",
				cli: &[],
				key: "internal.listen",
				check: |config| assert_eq!(config.internal.listen, Some("127.0.0.1:9101".parse().unwrap())),
				source: "listen",
			},
			Case {
				name: "flattened-socket-addr-from-file",
				toml: "[listen]\npreferred_v4 = \"192.0.2.1:443\"\n",
				cli: &[],
				key: "listen.preferred_v4",
				check: |config| assert_eq!(config.listen.preferred_v4, Some("192.0.2.1:443".parse().unwrap())),
				source: "preferred_v4",
			},
			#[cfg(unix)]
			Case {
				name: "int-list-from-file",
				toml: "[listen.unix]\nbind = \"/run/moq/internal.sock\"\n\n[listen.unix.allow]\nuid = [1001]\n",
				cli: &[],
				key: "listen.unix.allow.uid",
				check: |config| {
					assert_eq!(
						config.listen.unix.bind.as_deref(),
						Some(std::path::Path::new("/run/moq/internal.sock"))
					);
					assert_eq!(config.listen.unix.allow.uid, vec![1001]);
				},
				source: "uid",
			},
			Case {
				name: "newtype-from-file",
				toml: "[cluster.lan]\nenabled = true\napp = \"custom\"\n",
				cli: &[],
				key: "cluster.lan.app",
				check: |config| {
					assert_eq!(
						config.cluster.lan.app.as_ref().map(ToString::to_string).as_deref(),
						Some("custom")
					)
				},
				source: "app",
			},
			Case {
				name: "signed-int-from-file",
				toml: "[cluster.lan]\nenabled = true\npriority = -1\n",
				cli: &[],
				key: "cluster.lan.priority",
				check: |config| assert_eq!(config.cluster.lan.priority, Some(-1)),
				source: "priority",
			},
		]);
	}

	/// The environment beats the file and loses to the CLI.
	#[test]
	fn provenance_merge_from_the_environment() {
		if !test_env::Env::without(PROVENANCE_ENV)
			.set("MOQ_STATS_ENABLED", "true")
			.isolate()
		{
			return;
		}
		check_provenance(&[
			Case {
				name: "env-overrides-file",
				toml: "[stats]\nenabled = false\n",
				cli: &[],
				key: "stats.enabled",
				check: |config| assert!(config.stats.enabled),
				source: "MOQ_STATS_ENABLED",
			},
			Case {
				name: "cli-overrides-env-and-file",
				toml: "[stats]\nenabled = true\n",
				cli: &["--stats-enabled=false"],
				key: "stats.enabled",
				check: |config| assert!(!config.stats.enabled),
				source: "--stats-enabled",
			},
		]);
	}

	/// The hop limit follows the same precedence: environment over file, CLI over both.
	#[test]
	fn hop_limit_merges_from_the_environment() {
		if !test_env::Env::without(PROVENANCE_ENV)
			.set("MOQ_CLUSTER_MAX_HOPS", "6")
			.isolate()
		{
			return;
		}
		check_provenance(&[
			Case {
				name: "hop-limit-env-overrides-file",
				toml: "[cluster]\nmax_hops = 8\n",
				cli: &[],
				key: "cluster.max_hops",
				check: |config| assert_eq!(config.cluster.max_hops, Some(6)),
				source: "MOQ_CLUSTER_MAX_HOPS",
			},
			Case {
				name: "hop-limit-cli-overrides-env-and-file",
				toml: "[cluster]\nmax_hops = 8\n",
				cli: &["--cluster-max-hops", "4"],
				key: "cluster.max_hops",
				check: |config| assert_eq!(config.cluster.max_hops, Some(4)),
				source: "--cluster-max-hops",
			},
		]);
	}

	/// The variables the public prefixes could also be read from.
	const PUBLIC_ENV: &[&str] = &[
		"MOQ_AUTH_PUBLIC",
		"MOQ_AUTH_PUBLIC_SUBSCRIBE",
		"MOQ_AUTH_PUBLIC_PUBLISH",
		"MOQ_AUTH_URL",
	];

	/// The public prefixes arrive from the CLI and TOML alike.
	#[test]
	fn public_prefixes_merge_from_every_source() {
		if !test_env::Env::without(PUBLIC_ENV).isolate() {
			return;
		}

		let config = Config::parse([
			"moq-relay",
			"--auth-public-subscribe",
			"demo",
			"--auth-public-publish",
			"uploads",
		])
		.expect("config load");

		assert!(
			config.auth.validate(false).is_ok(),
			"CLI public flags must admit anonymous sessions"
		);
		assert_eq!(config.auth.public_subscribe, vec!["demo".parse().unwrap()]);
		assert_eq!(config.auth.public_publish, vec!["uploads".parse().unwrap()]);
		assert!(
			config
				.source("auth.public_subscribe")
				.is_some_and(|source| source.contains("--auth-public-subscribe")),
			"origin {:?}",
			config.source("auth.public_subscribe")
		);

		let toml = "[auth]\npublic = \"anon\"\n";
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("auth-public-toml.toml");
		std::fs::write(&path, toml).unwrap();
		let args = vec![std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
		let config = Config::parse(args).expect("toml load");
		assert_eq!(config.auth.public, vec!["anon".parse().unwrap()]);
	}

	/// The environment carries a list of public prefixes, comma separated.
	#[test]
	fn public_prefixes_merge_from_the_environment() {
		if !test_env::Env::without(PUBLIC_ENV)
			.set("MOQ_AUTH_PUBLIC_SUBSCRIBE", "from-env,other")
			.isolate()
		{
			return;
		}
		let config = Config::parse(["moq-relay"]).expect("env load");
		assert_eq!(
			config.auth.public_subscribe,
			vec!["from-env".parse().unwrap(), "other".parse().unwrap()]
		);
	}

	/// The public rule granting everything, as each source spells the empty prefix.
	fn everything(config: &Config) -> Option<(moq_auth::Prefixes, moq_auth::Prefixes)> {
		let grant = config.auth.public_grant()?;
		Some((grant.publish.path, grant.subscribe.path))
	}

	/// "Anyone may do anything" is the empty prefix, which the CLI and TOML both spell.
	#[test]
	fn the_empty_public_prefix_covers_everything() {
		if !test_env::Env::without(PUBLIC_ENV).isolate() {
			return;
		}
		let all = Some((moq_auth::Prefixes::all(), moq_auth::Prefixes::all()));

		for args in [
			&["moq-relay", "--auth-public", ""][..],
			&["moq-relay", "--auth-public="],
		] {
			let config = Config::parse(args.iter().copied()).expect("cli load");
			assert_eq!(everything(&config), all, "{args:?}");
		}

		let dir = tempfile::tempdir().unwrap();
		for (name, body) in [
			("string.toml", "[auth]\npublic = \"\"\n"),
			("list.toml", "[auth]\npublic = [\"\"]\n"),
		] {
			let path = dir.path().join(name);
			std::fs::write(&path, body).unwrap();
			let args = [std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
			let config = Config::parse(args).expect("toml load");
			assert_eq!(everything(&config), all, "{body}");
		}
	}

	/// The environment spells the empty prefix as a set but empty variable.
	#[test]
	fn the_empty_public_prefix_from_the_environment() {
		if !test_env::Env::without(PUBLIC_ENV).set("MOQ_AUTH_PUBLIC", "").isolate() {
			return;
		}
		let config = Config::parse(["moq-relay"]).expect("env load");
		assert_eq!(
			everything(&config),
			Some((moq_auth::Prefixes::all(), moq_auth::Prefixes::all()))
		);
	}

	/// A wildcard public rule is refused where it is read, from every source, naming the
	/// prefix to write instead.
	#[test]
	fn a_wildcard_public_rule_is_refused_from_every_source() {
		if !test_env::Env::without(PUBLIC_ENV).isolate() {
			return;
		}
		let err = Config::parse(["moq-relay", "--auth-public", "anon/**"]).unwrap_err();
		assert!(format!("{err:#}").contains("`anon` covers `anon`"), "{err:#}");

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("wildcard.toml");
		std::fs::write(&path, "[auth]\npublic = \"**\"\n").unwrap();
		let args = [std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
		let err = Config::parse(args).unwrap_err();
		assert!(
			format!("{err:#}").contains("the empty prefix covers every path"),
			"{err:#}"
		);
	}

	/// The variables a QUIC-LB setting could also be read from, current and released.
	const QUIC_LB_ENV: &[&str] = &[
		"MOQ_LISTEN_LB_ID",
		"MOQ_LISTEN_LB_NONCE",
		"MOQ_LISTEN_QUIC_LB_ID",
		"MOQ_LISTEN_QUIC_LB_NONCE",
	];

	/// Merge `body` as the config file named `name` with `cli`, and require that the
	/// listener refuses to start with an error containing `needle`.
	fn refuse_quic_lb(name: &str, body: &str, cli: &[&str], needle: &str) {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(name);
		std::fs::write(&path, body).unwrap();
		let mut args = vec![std::ffi::OsString::from("moq-relay"), std::ffi::OsString::from(&path)];
		args.extend(cli.iter().copied().map(std::ffi::OsString::from));
		let config = Config::parse(args).unwrap_or_else(|err| panic!("{name} parsed: {err}"));
		match config.listen.init(Default::default()) {
			Err(err) => assert!(err.to_string().contains(needle), "{name}: {err}"),
			Ok(_) => panic!("{name} started"),
		}
	}

	/// A QUIC-LB nonce with no server id stops startup from TOML, and CLI
	/// assignments override the same nested fields.
	///
	/// The CLI flag pair already requires `--listen-lb-id`, so this does not
	/// add a second command-line error for that spelling.
	#[test]
	fn quic_lb_nonce_and_conflicts_refuse_to_start() {
		if !test_env::Env::without(QUIC_LB_ENV).isolate() {
			return;
		}

		let err =
			Config::parse(["moq-relay", "--listen-lb-nonce", "8"]).expect_err("the flag pair is already required");
		assert!(err.to_string().contains("--listen-lb-id"), "{err}");

		refuse_quic_lb("nonce.toml", "[listen.lb]\nnonce = 8\n", &[], "requires --listen-lb-id");

		{
			let dir = tempfile::tempdir().unwrap();
			let path = dir.path().join("typed.toml");
			std::fs::write(&path, "[listen.lb]\nid = \"ab\"\nnonce = 8\n").unwrap();
			let config = Config::parse([std::ffi::OsString::from("moq-relay"), path.clone().into()]).expect("typed");
			let load_balancer = config.listen.lb;
			assert_eq!(load_balancer.id, Some("ab".parse().unwrap()));
			assert_eq!(load_balancer.nonce, Some(8));
			let config = Config::parse([
				std::ffi::OsString::from("moq-relay"),
				path.into(),
				"--listen-lb-id".into(),
				"ee".into(),
			])
			.expect("CLI overrides the same nested config field");
			let load_balancer = config.listen.lb;
			assert_eq!(load_balancer.id, Some("ee".parse().unwrap()));
			assert_eq!(load_balancer.nonce, Some(8));
		}
	}

	/// A QUIC-LB nonce from the environment with no server id stops startup too.
	#[test]
	fn quic_lb_env_nonce_without_an_id_refuses_to_start() {
		if !test_env::Env::without(QUIC_LB_ENV)
			.set("MOQ_LISTEN_LB_NONCE", "8")
			.isolate()
		{
			return;
		}
		let err = Config::parse(["moq-relay"]).expect_err("env nonce without id");
		assert!(err.to_string().contains("--listen-lb-id"), "{err}");
	}

	/// The released `--listen-quic-lb-*` spellings stop startup naming their
	/// replacement, from the command line and the environment alike.
	#[test]
	fn released_quic_lb_spellings_name_their_replacement() {
		if !test_env::Env::without(QUIC_LB_ENV)
			.set("MOQ_LISTEN_QUIC_LB_NONCE", "8")
			.isolate()
		{
			return;
		}
		let err = Config::parse(["moq-relay", "--listen-quic-lb-id", "ab"])
			.expect_err("released spellings are refused")
			.to_string();
		for line in [
			"--listen-quic-lb-id / MOQ_LISTEN_QUIC_LB_ID -> --listen-lb-id / MOQ_LISTEN_LB_ID",
			"--listen-quic-lb-nonce / MOQ_LISTEN_QUIC_LB_NONCE -> --listen-lb-nonce / MOQ_LISTEN_LB_NONCE",
		] {
			assert!(err.contains(line), "missing {line:?} from {err}");
		}
	}
}
