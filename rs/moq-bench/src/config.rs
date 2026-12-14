use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Range;

/// moq-bench configuration, loadable from CLI arguments, environment variables,
/// or a TOML file. Precedence is CLI > env > file > defaults.
///
/// Each `[min, max]` range is rolled once per connection, so a single config can
/// describe a heterogeneous swarm (e.g. some connections at 24fps, others at 60).
#[derive(usage_rs::Cli, Clone, Debug, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[usage(name = "moq-bench", version = env!("CARGO_PKG_VERSION"))]
#[usage(completion, settings)]
#[non_exhaustive]
pub struct Config {
	/// The broadcast namespace prefix. Each broadcast is published under
	/// `<name>/<run>/<connection>/<index>` and subscribers discover peers under `<name>`.
	#[usage(long, env = "MOQ_BENCH_NAME", default = "bench", setting = "name")]
	pub name: String,

	/// Run a 1:N benchmark around one named broadcast. The first connection
	/// publishes `<name>/<run>/<fanout>` and every remaining connection subscribes.
	#[usage(long, env = "MOQ_BENCH_FANOUT", setting = "fanout")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fanout: Option<String>,

	/// Enable churn with this many alternating media and lossless publishers.
	#[usage(long, env = "MOQ_BENCH_PUBLISHERS", setting = "publishers")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) publishers: Option<u64>,

	/// Seed for Zipf subscriber placement.
	#[usage(long, env = "MOQ_BENCH_SEED", default = "42", setting = "seed")]
	pub(crate) seed: u64,

	/// Media broadcast lifetime in milliseconds.
	#[usage(
		long,
		env = "MOQ_BENCH_MEDIA_LIFETIME_MS",
		default = "3200",
		setting = "media_lifetime_ms"
	)]
	pub(crate) media_lifetime_ms: u64,

	/// Lossless broadcast lifetime in milliseconds.
	#[usage(
		long,
		env = "MOQ_BENCH_CHAT_LIFETIME_MS",
		default = "2400",
		setting = "chat_lifetime_ms"
	)]
	pub(crate) chat_lifetime_ms: u64,

	/// Media subscription lifetime in milliseconds.
	#[usage(
		long,
		env = "MOQ_BENCH_MEDIA_REJOIN_MS",
		default = "1300",
		setting = "media_rejoin_ms"
	)]
	pub(crate) media_rejoin_ms: u64,

	/// Lossless subscription lifetime in milliseconds.
	#[usage(long, env = "MOQ_BENCH_CHAT_REJOIN_MS", default = "900", setting = "chat_rejoin_ms")]
	pub(crate) chat_rejoin_ms: u64,

	/// Lossless groups per burst.
	#[usage(long, env = "MOQ_BENCH_BURST", default = "8", setting = "burst")]
	pub(crate) burst: u64,

	/// Spread connection and subscription startup over this duration to avoid a thundering herd.
	#[usage(long, env = "MOQ_BENCH_STARTUP", default = "10s", setting = "startup")]
	pub(crate) startup: moq_tokio::cli::Duration,

	/// Stop the benchmark after this duration. Runs until interrupted if unset.
	#[usage(long, env = "MOQ_BENCH_DURATION", setting = "duration")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) duration: Option<moq_tokio::cli::Duration>,

	/// How often to log throughput stats.
	#[usage(long, env = "MOQ_BENCH_REPORT", default = "1s", setting = "report")]
	pub(crate) report: moq_tokio::cli::Duration,

	/// Number of connections (A) to establish. Rolled once for the whole run.
	#[usage(long, env = "MOQ_BENCH_CONNECTIONS", default = "1", setting = "connections")]
	pub connections: Range,

	/// Broadcasts published per connection (B), each with a single track.
	///
	/// `Option` because `--fanout` refuses to run alongside an explicit shape, and
	/// a materialized default cannot say whether one was given.
	#[usage(long, env = "MOQ_BENCH_BROADCASTS", setting = "broadcasts")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub broadcasts: Option<Range>,

	/// Other broadcasts each connection subscribes to (C), discovered via announcements.
	///
	/// `Option` for the same reason as [`Self::broadcasts`].
	#[usage(long, env = "MOQ_BENCH_SUBSCRIBE", setting = "subscribe")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub subscribe: Option<Range>,

	/// Frames per second per track (D). Zero leaves the track idle.
	#[usage(long, env = "MOQ_BENCH_FPS", default = "30", setting = "fps")]
	pub fps: Range,

	/// Bytes per frame (E).
	#[usage(long, env = "MOQ_BENCH_FRAME_SIZE", default = "1200", setting = "frame_size")]
	pub frame_size: Range,

	/// Zeroed frames per group (F) following the JSON keyframe. May be zero.
	#[usage(long, env = "MOQ_BENCH_GROUP_SIZE", default = "60", setting = "group_size")]
	pub group_size: Range,

	/// How far a group may fall behind the live edge before a subscriber skips it.
	///
	/// Defaults to the players' automatic budget, so loss and latency describe what a
	/// viewer would see. `0` keeps only the live edge: any group still in flight when
	/// the next one starts is skipped, so short groups measure skip timing instead.
	#[usage(long, env = "MOQ_BENCH_MAX_DELAY", default = "2s", setting = "max_delay")]
	pub(crate) max_delay: moq_tokio::cli::Duration,

	/// Write machine-readable stats to this file: one JSON line of cumulative
	/// counters per report interval. Truncates on start.
	#[usage(long, env = "MOQ_BENCH_OUTPUT", setting = "output")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub output: Option<std::path::PathBuf>,

	/// The MoQ client (QUIC/TLS) configuration.
	#[usage(flatten)]
	#[serde(default)]
	pub client: moq_tokio::connect::Peer,

	/// QUIC transport tuning (`--quic-*`).
	#[usage(flatten)]
	#[serde(default)]
	pub quic: moq_tokio::quic::Config,

	/// Log configuration.
	#[usage(flatten)]
	#[serde(default)]
	pub log: moq_tokio::Log,

	/// Load configuration from this TOML file. CLI flags still take precedence.
	#[usage(long)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub file: Option<String>,

	/// Run another tool instead of generating load.
	#[usage(subcommand)]
	#[serde(skip)]
	pub(crate) command: Option<Command>,

	/// Provenance from the last [`Self::parse_and_merge`].
	#[usage(skip)]
	#[serde(skip)]
	origins: Option<Origins>,
}

/// The merge's resolved values and provenance.
///
/// `Resolved` holds every setting's value verbatim, `?jwt=` URLs and connection tokens
/// included, and its derived `Debug` prints them all, which would put them in
/// `Config::load`'s trace. Only provenance is read.
#[derive(Clone)]
struct Origins(usage_rs::config::Resolved);

impl std::fmt::Debug for Origins {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Origins(..)")
	}
}

/// A tool that runs instead of the load generator.
#[derive(usage_rs::Subcommands, Clone, Debug)]
pub(crate) enum Command {
	/// Sample the CPU, memory, and sockets of the process under test (Linux only).
	Host(crate::host::Args),
	/// Publish and follow named broadcasts through one relay, reporting each reader's gaps.
	Replay(Box<crate::replay::Args>),
}

impl Default for Config {
	fn default() -> Self {
		Self {
			name: "bench".into(),
			fanout: None,
			publishers: None,
			seed: 42,
			media_lifetime_ms: 3200,
			chat_lifetime_ms: 2400,
			media_rejoin_ms: 1300,
			chat_rejoin_ms: 900,
			burst: 8,
			startup: Duration::from_secs(10).into(),
			duration: None,
			report: Duration::from_secs(1).into(),
			connections: Range::new(1, 1),
			broadcasts: None,
			subscribe: None,
			fps: Range::new(30, 30),
			frame_size: Range::new(1200, 1200),
			group_size: Range::new(60, 60),
			max_delay: Duration::from_secs(2).into(),
			output: None,
			client: Default::default(),
			quic: Default::default(),
			log: Default::default(),
			file: None,
			command: None,
			origins: None,
		}
	}
}

impl Config {
	/// Parse from CLI args, optionally merging a TOML file, refuse any `MOQ_*`
	/// variable the load generator does not read, then init the logger.
	pub fn load() -> anyhow::Result<Self> {
		let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
		// `#[usage(completion)]` installs the `__complete_word__` interception in the
		// generated `parse()`, which this loader does not use: without this the request
		// would reach the ordinary grammar and be refused. Recognized before the parse,
		// because a completion is not a command this binary runs.
		if let Some(reply) = Self::completion_request(args.get(1..).unwrap_or_default()) {
			print!("{reply}");
			std::process::exit(0);
		}
		let config = Self::parse_and_merge(args)?;
		config.refuse_unknown_env()?;
		// `replay` takes its own log flags and installs its own logger.
		if !matches!(config.command, Some(Command::Replay(_))) {
			config.log.init()?;
		}
		tracing::trace!(?config, "final config");
		Ok(config)
	}

	/// Refuse every `MOQ_*` variable the load generator does not read.
	///
	/// By hand rather than with `#[usage(unknown_env)]`, which would refuse it for `host`
	/// too: the sampler reads no environment, and runs beside a relay whose own `MOQ_*`
	/// settings would otherwise be refused as unknown.
	fn refuse_unknown_env(&self) -> anyhow::Result<()> {
		if self.command.is_some() {
			return Ok(());
		}
		let env: Vec<_> = std::env::vars_os().map(|(name, _)| name).collect();
		let unknown = usage_rs::argv::env::unknown(Self::spec().root, "MOQ_", &[], env.iter().map(|n| n.as_os_str()));
		anyhow::ensure!(
			unknown.is_empty(),
			"unknown environment variables under 'MOQ_': {}",
			unknown.join(", ")
		);
		Ok(())
	}

	/// The released spellings in use, each paired with what replaced it.
	///
	/// Refused in `parse_and_merge`, before anything reads the config: those
	/// spellings land on hidden fields that nothing honors, so continuing would dial
	/// with settings the command line never asked for.
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut deprecated = self.client.deprecated();
		deprecated.extend(self.quic.deprecated());
		deprecated
	}

	/// Merge CLI, environment, then TOML, then declared defaults.
	pub(crate) fn parse_and_merge<I, T>(args: I) -> anyhow::Result<Self>
	where
		I: IntoIterator<Item = T>,
		T: Into<std::ffi::OsString> + Clone,
	{
		let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
		let argv = args
			.iter()
			.skip(1)
			.map(std::ffi::OsString::as_os_str)
			.collect::<Vec<_>>();
		if let Some((command, rest)) = argv.split_first() {
			let command = match command.to_str() {
				Some("host") => Some(Command::Host(crate::host::parse(rest)?)),
				Some("replay") => Some(Command::Replay(Box::new(crate::replay::parse(rest)?))),
				_ => None,
			};
			if command.is_some() {
				return Ok(Self {
					command,
					..Self::default()
				});
			}
		}
		// Help and version are questions rather than failures. Answered and exited
		// here, because wrapping them renders an empty `anyhow` error and exits
		// non-zero having printed nothing. A real failure still comes back as an
		// error, so a caller that parses synthetic args keeps its Result.
		let (config, cli_layer) = match Config::parse_from_with_settings(&argv) {
			Ok(parsed) => parsed,
			Err(err) => {
				let answer = moq_tokio::cli::answer(Config::spec(), Config::command(), &argv, err);
				if answer.is_question() {
					answer.exit();
				}
				anyhow::bail!("{}", answer.message());
			}
		};
		// Declared for help and completions, but parsed above: reaching here means
		// load generator flags came first, and they configure nothing it runs.
		anyhow::ensure!(
			config.command.is_none(),
			"`moq-bench host` and `moq-bench replay` take only their own flags, given after the subcommand"
		);
		let env = usage_rs::config::EnvLayer::from_process();
		let file_path = config.file.clone();
		let file_body = file_path
			.as_ref()
			.map(|path| std::fs::read_to_string(path).map(|source| (path.clone(), source)))
			.transpose()?;
		let file_value = file_body
			.as_ref()
			.map(|(_, source)| toml::from_str::<toml::Value>(source))
			.transpose()?;
		let file = file_body
			.as_ref()
			.zip(file_value.as_ref())
			.map(|((path, _), value)| moq_tokio::cli::FileSource {
				path: std::path::Path::new(path),
				value,
			});
		// The released CLI spellings live on hidden fields that a file merge's TOML
		// round-trip drops, so they are collected from the parse and reported with
		// the file's own released keys in one message.
		let mut deprecated = config.deprecated();
		let (mut config, resolved) = moq_tokio::cli::Merge {
			registry: Self::SETTINGS_REGISTRY,
			cli: &cli_layer,
			env: &env,
			file,
		}
		.apply(config)
		.map_err(|err| anyhow::anyhow!("{err}"))?;
		deprecated.extend(config.deprecated());
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		config.origins = Some(Origins(resolved));
		// `Stats::report` feeds this into `kio::clock::interval`, which panics on a
		// zero period. Reject it up front with a clear message.
		anyhow::ensure!(!config.report().is_zero(), "--report must be greater than 0s");
		if let Some(publishers) = config.publishers {
			anyhow::ensure!(
				config.fanout.is_none() && config.broadcasts.is_none() && config.subscribe.is_none(),
				"--publishers owns the churn shape"
			);
			anyhow::ensure!(
				publishers >= 2
					&& config
						.connections
						.min
						.min(config.connections.max)
						.saturating_sub(publishers)
						>= 2,
				"churn needs at least two publishers and two subscribers"
			);
			anyhow::ensure!(
				[
					config.media_lifetime_ms,
					config.chat_lifetime_ms,
					config.media_rejoin_ms,
					config.chat_rejoin_ms,
					config.burst
				]
				.into_iter()
				.all(|v| v > 0),
				"churn lifetimes, rejoin intervals and burst must be positive"
			);
		}
		if let Some(fanout) = &config.fanout {
			anyhow::ensure!(!fanout.is_empty(), "--fanout must name a broadcast");
			let connections = config.connections();
			anyhow::ensure!(
				connections.min.min(connections.max) >= 2,
				"--fanout requires at least 2 connections (one publisher and one subscriber)"
			);
			anyhow::ensure!(
				config.broadcasts.is_none() && config.subscribe.is_none(),
				"--fanout owns the publish/subscribe shape; omit --broadcasts and --subscribe"
			);
		}
		if config.publishes() && config.expects_delivery() {
			anyhow::ensure!(
				config.fps.min.min(config.fps.max) > 0,
				"subscribing to generated media requires --fps greater than 0"
			);
			if config.fanout.is_none() {
				let connections = config.connections.min.min(config.connections.max).max(1);
				let broadcasts = config.broadcasts();
				let available = (connections - 1).saturating_mul(broadcasts.min.min(broadcasts.max));
				let subscribe = config.subscribe();
				anyhow::ensure!(
					subscribe.min.max(subscribe.max) <= available,
					"--subscribe exceeds the {available} peer broadcasts guaranteed by --connections and --broadcasts"
				);
			}
		}
		Ok(config)
	}

	/// Where a dotted setting key got its value, when this config was loaded
	/// through [`Self::parse_and_merge`].
	pub fn source(&self, key: &str) -> Option<&str> {
		self.origins
			.as_ref()
			.and_then(|origins| origins.0.origin_key(key))
			.map(usage_rs::config::Origin::describe)
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	/// The named 1:N broadcast, when fan-out mode is enabled.
	pub fn fanout(&self) -> Option<&str> {
		self.fanout.as_deref()
	}

	pub fn startup(&self) -> Duration {
		self.startup.into()
	}

	pub fn report(&self) -> Duration {
		self.report.into()
	}

	pub fn connections(&self) -> Range {
		self.connections
	}

	pub fn broadcasts(&self) -> Range {
		self.broadcasts.unwrap_or(Range::new(1, 1))
	}

	pub fn subscribe(&self) -> Range {
		self.subscribe.unwrap_or(Range::new(0, 0))
	}

	pub fn fps(&self) -> Range {
		self.fps
	}

	pub fn frame_size(&self) -> Range {
		self.frame_size
	}

	pub fn group_size(&self) -> Range {
		self.group_size
	}

	pub fn max_delay(&self) -> Duration {
		self.max_delay.into()
	}

	/// Whether this configuration expects subscribers to receive media.
	pub fn expects_delivery(&self) -> bool {
		self.publishers.is_some() || self.fanout.is_some() || self.subscribe().min.max(self.subscribe().max) > 0
	}

	/// Whether any connection may publish a generated broadcast.
	pub fn publishes(&self) -> bool {
		self.broadcasts().min.max(self.broadcasts().max) > 0
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `Config::load` traces the merged config: neither the dial URL's credentials nor a
	/// connection token may print, while provenance still answers.
	#[test]
	fn debug_redacts_credentials() {
		if !test_env::Env::without(&["MOQ_CONNECT", "MOQ_CONNECT_TOKEN"]).isolate() {
			return;
		}
		let config = Config::parse_and_merge([
			"moq-bench",
			"--connect=https://user:SECRET1@relay.example/SECRET2?jwt=SECRET3",
			"--connect-token=SECRET4",
		])
		.unwrap();
		assert_eq!(config.client.target.tokens.len(), 1);
		let debug = format!("{config:?}");
		assert!(!debug.contains("SECRET"), "Debug must not leak a credential: {debug}");
		assert!(debug.contains("relay.example"), "Debug keeps the address: {debug}");
		assert_eq!(config.source("connect.url"), Some("--connect"));
		assert_eq!(config.source("connect.tokens"), Some("--connect-token"));
	}

	#[test]
	fn readiness_refuses_unreachable_or_idle_generated_media() {
		for args in [
			vec!["--connections", "2:4", "--broadcasts", "1:3", "--subscribe", "2"],
			vec!["--connections", "4:2", "--broadcasts", "3:1", "--subscribe", "2"],
			vec!["--connections", "2", "--subscribe", "1", "--fps", "0:30"],
			vec!["--connections", "2", "--fanout", "test", "--fps", "30:0"],
		] {
			let result = Config::parse_and_merge(std::iter::once("moq-bench").chain(args.clone()));
			let error = result.unwrap_err().to_string();
			assert!(
				error.contains(if args.contains(&"--fps") {
					"--fps"
				} else {
					"--subscribe"
				}),
				"{args:?}: {error}"
			);
		}
		let config = Config::parse_and_merge([
			"moq-bench",
			"--connections",
			"1",
			"--broadcasts",
			"0",
			"--subscribe",
			"9",
			"--fps",
			"0",
		])
		.unwrap();
		assert_eq!(config.subscribe(), Range::new(9, 9));
	}

	#[test]
	fn cli_overrides_toml() {
		let toml = r#"
connections = 100
fps = "24:60"

[client]
url = "https://example.com"
tls.insecure = true
"#;
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("bench.toml");
		std::fs::write(&path, toml).unwrap();

		// No CLI flag: TOML values survive the re-parse.
		let args = vec![
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.clone().into(),
		];
		let config = Config::parse_and_merge(args).unwrap();
		assert_eq!(config.connections(), Range::new(100, 100));
		assert_eq!(config.fps(), Range::new(24, 60));
		assert_eq!(
			config.client.target.url.as_ref().unwrap().as_str(),
			"https://example.com/"
		);
		assert_eq!(config.client.config.tls.insecure, Some(true));

		// CLI flag wins over the TOML value.
		let args = vec![
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.into(),
			std::ffi::OsString::from("--connections"),
			std::ffi::OsString::from("5:10"),
			std::ffi::OsString::from("--connect-tls-insecure=false"),
		];
		let config = Config::parse_and_merge(args).unwrap();
		assert_eq!(config.connections(), Range::new(5, 10));
		// Untouched TOML field is still intact.
		assert_eq!(config.fps(), Range::new(24, 60));
		assert_eq!(config.client.config.tls.insecure, Some(false));
	}

	#[test]
	fn output_survives_toml_merge() {
		// Optional fields participate in the same source order as concrete defaults.
		let toml = r#"
output = "stats.jsonl"

[client]
url = "https://example.com"
"#;
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("bench.toml");
		std::fs::write(&path, toml).unwrap();

		let args = vec![
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.into(),
		];
		let config = Config::parse_and_merge(args).unwrap();
		assert_eq!(config.output.as_deref(), Some(std::path::Path::new("stats.jsonl")));
	}

	#[test]
	fn zero_report_is_rejected() {
		// A zero report interval would panic `kio::clock::interval`; reject it early.
		let err = Config::parse_and_merge(["moq-bench", "--report", "0s"]).unwrap_err();
		assert!(err.to_string().contains("report"), "unexpected error: {err}");
	}

	/// `main` reads `client.target.url` as a plain field, which a released
	/// `--client-connect` never reaches. Refuse the run and name `--connect`, rather
	/// than fail the `--connect is required` check the operator thinks they passed.
	#[test]
	fn the_released_connect_spelling_is_refused() {
		let err = Config::parse_and_merge(["moq-bench", "--client-connect", "https://relay.example.com"])
			.expect_err("must refuse")
			.to_string();
		assert!(
			err.contains("--client-connect / MOQ_CLIENT_CONNECT -> --connect / MOQ_CONNECT"),
			"{err}"
		);
	}

	#[test]
	fn a_default_run_publishes_without_expecting_delivery() {
		let config = Config::parse_and_merge(["moq-bench"]).unwrap();
		assert!(!config.expects_delivery());
		assert!(config.publishes());
	}

	#[test]
	fn zero_max_delay_keeps_only_the_live_edge() {
		let config = Config::parse_and_merge(["moq-bench", "--max-delay", "0"]).unwrap();
		assert_eq!(config.max_delay(), Duration::ZERO);
	}

	#[test]
	fn fanout_owns_the_connection_roles() {
		let config = Config::parse_and_merge(["moq-bench", "--fanout", "chat", "--connections", "100"]).unwrap();
		assert_eq!(config.fanout(), Some("chat"));
		assert!(config.expects_delivery());

		let err = Config::parse_and_merge([
			"moq-bench",
			"--fanout",
			"chat",
			"--connections",
			"100",
			"--subscribe",
			"1",
		])
		.unwrap_err();
		assert!(err.to_string().contains("owns the publish/subscribe shape"));
	}

	#[test]
	fn fanout_requires_a_publisher_and_subscriber() {
		let err = Config::parse_and_merge(["moq-bench", "--fanout", "chat", "--connections", "1"]).unwrap_err();
		assert!(err.to_string().contains("at least 2 connections"));
	}

	/// Help and version are answered, not wrapped as failures.
	///
	/// Usage renders those variants as an empty string through `render_failure`,
	/// because the generated `parse()` is expected to take them first. This loader
	/// parses twice for the TOML merge and never reaches that code, so wrapping
	/// them exited non-zero having printed nothing.
	#[test]
	fn help_and_version_are_questions() {
		for flag in ["--help", "-h", "--version", "-V"] {
			let argv = [std::ffi::OsStr::new(flag)];
			let err = Config::parse_from(&argv).unwrap_err();
			let answer = moq_tokio::cli::answer(Config::spec(), Config::command(), &argv, err);
			assert!(answer.is_question(), "{flag} was treated as a failure");
			assert!(!answer.message().trim().is_empty(), "{flag} rendered nothing");
		}
	}

	/// `--interval 0s` must be rejected at parse time: with no pacing the sampler
	/// busy-loops over /proc on the very hosts it is meant to be harmless on.
	#[test]
	fn host_refuses_a_zero_interval() {
		let err = Config::parse_and_merge(["moq-bench", "host", "--interval", "0s"]).unwrap_err();
		assert!(err.to_string().contains("greater than 0s"), "unexpected error: {err}");
	}

	/// The sampler's `--duration` and `--output` are its own, not the generator's.
	#[test]
	fn host_takes_its_own_flags() {
		let config = Config::parse_and_merge([
			"moq-bench",
			"host",
			"--pid",
			"7",
			"--duration",
			"5s",
			"--output",
			"host.jsonl",
		])
		.unwrap();
		assert!(matches!(config.command, Some(Command::Host(_))));
		assert!(config.duration.is_none());
		assert!(config.output.is_none());

		let config = Config::parse_and_merge(["moq-bench"]).unwrap();
		assert!(config.command.is_none());
	}

	/// An unknown `MOQ_*` variable is refused for the generator, but not for `host`.
	#[test]
	fn unknown_env_refused_except_for_host() {
		if !test_env::Env::default().set("MOQ_BENCH_TYPO", "1").isolate() {
			return;
		}
		let config = Config::parse_and_merge(["moq-bench"]).unwrap();
		let error = config.refuse_unknown_env().unwrap_err().to_string();
		assert!(error.contains("MOQ_BENCH_TYPO"), "{error}");

		let host = Config::parse_and_merge(["moq-bench", "host", "--pid", "1"]).unwrap();
		host.refuse_unknown_env().unwrap();
	}

	/// A generator flag beside `host` would configure nothing, so it is an error.
	#[test]
	fn host_refuses_generator_flags() {
		for argv in [
			&["moq-bench", "--fps", "60", "host"][..],
			&["moq-bench", "--file", "bench.toml", "host"][..],
			&["moq-bench", "host", "--fps", "60"][..],
		] {
			assert!(Config::parse_and_merge(argv).is_err(), "{argv:?} was accepted");
		}
	}

	#[test]
	fn env_overrides_toml_and_cli_overrides_env() {
		if !test_env::Env::default().set("MOQ_BENCH_NAME", "from-env").isolate() {
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("bench.toml");
		std::fs::write(&path, "name = \"from-file\"\nconnections = 100\n").unwrap();

		let config = Config::parse_and_merge([
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.clone().into(),
		])
		.unwrap();
		assert_eq!(config.name(), "from-env");
		assert!(config.source("name").unwrap().contains("MOQ_BENCH_NAME"));

		let config = Config::parse_and_merge([
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.into(),
			std::ffi::OsString::from("--name"),
			std::ffi::OsString::from("from-cli"),
		])
		.unwrap();
		assert_eq!(config.name(), "from-cli");
		assert!(config.source("name").unwrap().contains("--name"));
	}

	/// `[client]` in the file is the serde name; the registry key is `connect.*`.
	/// Provenance has to follow that alias, or `source("connect.url")` looks unset.
	#[test]
	fn file_client_table_records_connect_provenance() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("bench.toml");
		std::fs::write(&path, "[client]\nurl = \"https://from-file.example\"\n").unwrap();

		let config = Config::parse_and_merge([
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.clone().into(),
		])
		.unwrap();
		assert_eq!(
			config.client.target.url.as_ref().unwrap().as_str(),
			"https://from-file.example/"
		);
		let source = config
			.source("connect.url")
			.unwrap_or_else(|| panic!("missing file origin, got {:?}", config.source("connect.url")));
		assert!(
			source.contains("url") || source.contains("bench.toml"),
			"origin {source:?} should name the file"
		);

		let config = Config::parse_and_merge([
			std::ffi::OsString::from("moq-bench"),
			std::ffi::OsString::from("--file"),
			path.into(),
			std::ffi::OsString::from("--connect"),
			std::ffi::OsString::from("https://from-cli.example"),
		])
		.unwrap();
		assert_eq!(
			config.client.target.url.as_ref().unwrap().as_str(),
			"https://from-cli.example/"
		);
		assert!(
			config
				.source("connect.url")
				.is_some_and(|source| source.contains("--connect")),
			"origin {:?}",
			config.source("connect.url")
		);
	}
}
