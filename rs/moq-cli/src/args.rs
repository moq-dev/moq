//! The unified moq-cli argument surface.
//!
//! Grammar: `moq <MoQ side> <stage> [-- <stage>]...`, where a stage is
//! `<import|export> <endpoint> [endpoint opts]`, plus `moq <MoQ side> play` for
//! native playback, `moq <MoQ side> announced [prefix]` to follow what is announced, and
//! `moq <MoQ side> fetch <track>` to read one group.
//!
//! - The MoQ side (`--connect`, the `--listen*` transport binds, `--cluster-lan`,
//!   and `--cluster-connect` / `--cluster-api-url`; all optional, at least
//!   one) attaches the shared Origin to the MoQ network, and comes before the
//!   first stage. They compose: dial a relay, accept incoming sessions, mesh
//!   with the LAN, and join a cluster all at once.
//! - `import` routes media INTO MoQ from one source; `export` routes it OUT to
//!   one sink. The verb fixes the data direction (and thus, for the
//!   bidirectional gateways, whether `--connect`/`--listen` push or pull).
//! - `devices` and `token` touch no network at all, so they're the verbs that take
//!   no MoQ side. That's why the requirement is enforced per-verb
//!   ([`MoqSide::validate`]) rather than by the parser: an argument group can't be
//!   conditional on the subcommand.
//! - The endpoint is one subcommand: a container format (`ts`, `fmp4`, ... read
//!   from stdin on import, written to stdout on export) or a gateway (`hls`,
//!   `rtmp`, `srt`, `webrtc`, `archive`). Exactly one per stage, so "which endpoint" is
//!   unambiguous and there's no silently-ignored flag.
//! - `--` starts another stage on the same Origin and the same MoQ attachment, so
//!   one process can bridge several broadcasts (or both directions at once). Usage
//!   can't express a repeated subcommand, so [`Invocation`] splits argv on `--`
//!   and runs each chunk through a real parser: every stage keeps full validation
//!   and its own `--help`. That claims `--` from Usage, which would otherwise treat
//!   it as the end-of-options marker. The only positional it could have escaped is
//!   an `import hls` playlist path starting with `-`, which `./-name` covers, so
//!   the separator stays unconditional rather than context-sensitive.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use moq_mux::container::ts::{TrackFilter, TrackKind};

use crate::publish::PublishFormat;
use crate::subscribe::{
	AnnexBCodec, CatalogFormatArg, ExportMode, RtpArgs, SelectArgs, SubscribeArgs, TextFormat, TsMode,
};

// The globals plus the first stage; later stages are parsed as a [`Stage`]. Keep
// the doc comment to one line: Usage renders the rest as `--help` body text, where
// rustdoc links read as noise.
/// moq-cli: a media router that wires endpoints onto a shared MoQ Origin.
#[derive(usage_rs::Cli, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "moq", version = env!("CARGO_PKG_VERSION"))]
#[usage(completion, settings, unknown_env(prefix = "MOQ_"))]
#[usage(after_help = "Separate additional import/export stages with `--`; they share one \
                        connection and one Origin. Every `--` starts a stage, so it is not an \
                        end-of-options marker: write a path starting with `-` as `./-name`.")]
pub struct Cli {
	/// The MoQ attachment, shared by both directions.
	#[usage(flatten)]
	pub moq: MoqSide,

	/// Logging configuration.
	#[usage(flatten, help_heading = "Tuning")]
	pub log: moq_tokio::Log,

	/// The verb and endpoint.
	#[usage(subcommand)]
	pub command: Command,
}

// `no_binary_name` because the chunk after a `--` starts at the verb, and the
// globals are deliberately absent: `--connect` past the first stage would
// read like it scopes that stage, when there is only ever one connection. As with
// [`Cli`], the doc comment stays one line because Usage shows it in `--help`.
/// A stage after the first: the verb and endpoint, without the globals.
#[derive(usage_rs::Cli, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "moq")]
#[usage(completion, settings)]
pub struct Stage {
	/// The verb and endpoint.
	#[usage(subcommand)]
	pub command: Command,
}

/// The whole command line: the globals plus one or more `--`-separated stages.
pub struct Invocation {
	/// Logging configuration.
	pub log: moq_tokio::Log,

	/// The MoQ attachment, shared by every stage.
	pub moq: MoqSide,

	/// The MoQ-side flags the command line typed, each once, in order.
	///
	/// Only [`Self::reject`] and [`Self::dial_only`] read it. A verb refuses a MoQ
	/// side the user asked for, and an exported `MOQ_CONNECT` is not an ask: it is a
	/// standing setting for the publishing this shell usually does, and it would
	/// otherwise make `moq auth` and `moq completion` fail for everyone who has one.
	/// Read from the parse itself rather than from the built fields, so a flag added
	/// to any flattened config is refused without anyone listing it here.
	given: Vec<&'static usage_rs::Flag<'static>>,

	/// The stages, in the order given. Never empty.
	pub stages: Vec<Command>,

	/// The settings the first stage's flags were given for, which `auth serve` layers
	/// over its config file.
	pub settings: usage_rs::config::CliLayer,
}

/// Broad category for an invocation parse failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseErrorKind {
	/// An argument or flag was not recognized.
	UnknownArgument,
	/// A command or stage was missing.
	MissingSubcommand,
	/// An argument value or deprecated spelling was invalid.
	ValueValidation,
	/// Help was requested.
	DisplayHelp,
	/// Version information was requested.
	DisplayVersion,
	/// Another parser constraint failed.
	Other,
}

/// An owned, rendered invocation parse failure.
#[derive(Debug)]
pub struct ParseError {
	kind: ParseErrorKind,
	message: String,
}

impl ParseError {
	/// The broad failure category.
	#[cfg_attr(not(test), expect(dead_code, reason = "only tests use it"))]
	pub fn kind(&self) -> ParseErrorKind {
		self.kind
	}

	fn new(kind: ParseErrorKind, message: impl Into<String>) -> Self {
		Self {
			kind,
			message: message.into(),
		}
	}

	fn exit(self) -> ! {
		if matches!(self.kind, ParseErrorKind::DisplayHelp | ParseErrorKind::DisplayVersion) {
			print!("{}", self.message);
			std::process::exit(0);
		}
		eprint!("{}", self.message);
		std::process::exit(2)
	}
}

impl std::fmt::Display for ParseError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.message)
	}
}

impl std::error::Error for ParseError {}

/// Whether `flag` is one of the flags `T` declares.
fn owns<T: usage_rs::spec::CommandArgs>(flag: &usage_rs::Flag<'_>) -> bool {
	T::COMMAND.flags.iter().any(|own| own.key == flag.key)
}

impl Invocation {
	/// Parse the given arguments synchronously, exiting with Usage's rendered message on error.
	pub fn parse_from(args: Vec<OsString>) -> Self {
		match Self::try_parse_from(args) {
			Ok(parsed) => parsed,
			Err(err) => err.exit(),
		}
	}

	/// Refuse every MoQ-side flag on a verb that runs locally and takes none, rather
	/// than silently ignoring it.
	///
	/// `--broadcast` counts: a local verb has no content, and next to `auth generate`
	/// it reads like it scopes the key, which `--root` does. Answered from what the
	/// command line said, never from the environment; see [`Self::given`].
	pub fn reject(&self, command: &str) -> anyhow::Result<()> {
		if let Some(flags) = Self::names(self.given.iter()) {
			anyhow::bail!("`{command}` runs locally and takes no MoQ side; drop {flags}");
		}
		Ok(())
	}

	/// Refuse every MoQ-side flag but the dial and those in `allow`, on a verb that
	/// only reads from a relay: a listener, cluster, or auth policy it would never
	/// serve is not silently ignored. The dial is `--connect*` and the `--quic-*`
	/// settings it dials with. Answered from the command line, like
	/// [`Self::reject`].
	pub fn dial_only(&self, command: &str, allow: &[&str]) -> anyhow::Result<()> {
		let dials = |flag: &&&usage_rs::Flag<'_>| {
			owns::<moq_tokio::connect::Config>(flag)
				|| owns::<moq_tokio::connect::Target>(flag)
				|| owns::<moq_tokio::quic::Config>(flag)
				|| allow
					.iter()
					.any(|name| name.strip_prefix("--").is_some_and(|name| flag.longs.contains(&name)))
		};

		if let Some(flags) = Self::names(self.given.iter().filter(|flag| !dials(flag))) {
			anyhow::bail!("`{command}` only dials a relay with --connect; drop {flags}");
		}
		Ok(())
	}

	/// Refuse reconnect policy settings on a one-shot dial. The settings would otherwise be
	/// silently ignored after the client is configured with `Mode::Once`.
	pub fn one_shot(&self, command: &str) -> anyhow::Result<()> {
		let reconnect = |flag: &&&usage_rs::Flag<'_>| {
			flag.longs
				.first()
				.is_some_and(|name| name.starts_with("connect-backoff-") || name.starts_with("connect-goaway-"))
		};
		if let Some(flags) = Self::names(self.given.iter().filter(reconnect)) {
			anyhow::bail!("`{command}` connects once and takes no reconnect settings; drop {flags}");
		}
		Ok(())
	}

	/// Refuse listener, auth, and drain settings when nothing listens, rather
	/// than silently ignoring them. Answered from the command line, like
	/// [`Self::reject`].
	pub fn unserved(&self) -> anyhow::Result<()> {
		if self.moq.serves() {
			return Ok(());
		}
		let listens = |flag: &&&usage_rs::Flag<'_>| {
			owns::<moq_tokio::listen::Config>(flag)
				|| owns::<moq_relay::auth::Config>(flag)
				|| flag.longs.contains(&"drain-timeout")
		};
		if let Some(flags) = Self::names(self.given.iter().filter(listens)) {
			anyhow::bail!(
				"{flags} configure a listener, but none is bound; add --listen, --listen-tcp-bind, --listen-unix-bind, or --cluster-lan"
			);
		}
		Ok(())
	}

	/// `--a, --b` for the flags given, or `None` when there are none.
	fn names<'a>(flags: impl Iterator<Item = &'a &'static usage_rs::Flag<'static>>) -> Option<String> {
		let names: Vec<String> = flags.map(|flag| format!("--{}", flag.longs[0])).collect();
		(!names.is_empty()).then(|| names.join(", "))
	}

	/// Split `argv` on `--` and run each chunk through a real parser.
	pub fn try_parse_from<I, T>(argv: I) -> Result<Self, ParseError>
	where
		I: IntoIterator<Item = T>,
		T: Into<OsString>,
	{
		let argv: Vec<OsString> = argv.into_iter().map(Into::into).collect();
		let mut chunks = argv.split(|arg| arg == OsStr::new("--"));

		// `split` always yields at least one chunk, even for an empty argv; Usage then
		// reports the missing subcommand as usual.
		let first = chunks.next().unwrap_or_default();
		let first = first.iter().skip(1).map(OsString::as_os_str).collect::<Vec<_>>();
		let (cli, settings) = Cli::parse_from_with_settings(&first)
			.map_err(|err| parse_error(Cli::spec(), Cli::command(), &first, err))?;
		let given = MoqSide::given(&first);

		let mut deprecated = cli.moq.deprecated();
		deprecated.extend(cli.command.deprecated());
		let mut stages = vec![cli.command.current()];
		for chunk in chunks {
			// A trailing or doubled `--` leaves an empty chunk, which Usage would report as a
			// bare missing-subcommand usage dump. Name what's actually wrong instead.
			if chunk.is_empty() {
				return Err(ParseError::new(
					ParseErrorKind::MissingSubcommand,
					"error: `--` starts another stage, so it must be followed by `import` or `export`\n",
				));
			}

			let chunk = chunk.iter().map(OsString::as_os_str).collect::<Vec<_>>();
			let command = Stage::parse_from(&chunk)
				.map_err(|err| parse_error(Stage::spec(), Stage::command(), &chunk, err))?
				.command;
			deprecated.extend(command.deprecated());
			stages.push(command.current());
		}

		// Before anything reads the config: a released spelling parses into a hidden
		// field that nothing honors, so continuing would run on settings the command
		// line never asked for. Every stage is in by now, since a stage can carry a
		// config of its own. A Usage error, since that is what this is.
		if !deprecated.is_empty() {
			return Err(ParseError::new(
				ParseErrorKind::ValueValidation,
				format!("error: {deprecated}\n"),
			));
		}

		for stage in &mut stages {
			let endpoint = match stage {
				Command::Import(Import {
					source: ImportSource::Srt(args),
					..
				}) => &mut args.endpoint,
				Command::Export(Export {
					sink: ExportSink::Srt(args),
					..
				}) => &mut args.endpoint,
				_ => continue,
			};
			endpoint
				.resolve_encryption()
				.map_err(|err| ParseError::new(ParseErrorKind::ValueValidation, format!("error: {err}\n")))?;
		}

		Ok(Self {
			log: cli.log,
			moq: cli.moq,
			given,
			stages,
			settings,
		})
	}

	/// Reject the stage combinations a single process can't run.
	///
	/// Called before anything binds a port or dials out, so a refused invocation has
	/// no side effects to unwind.
	pub fn validate(&self) -> anyhow::Result<()> {
		if !self.stages.iter().all(Command::is_stageable) {
			let listener_settings = self.given.iter().filter(|flag| flag.longs.contains(&"drain-timeout"));
			if let Some(flags) = Self::names(listener_settings) {
				anyhow::bail!("{flags} configure listening import/export stages");
			}
		}

		for command in &self.stages {
			#[cfg(feature = "capture")]
			if let Command::Import(import) = command
				&& let ImportSource::Capture(capture) = &import.source
			{
				capture.validate()?;
			}
			if let Command::Import(import) = command
				&& let ImportSource::Raw(raw) = &import.source
			{
				anyhow::ensure!(
					!(import.metrics.is_some() && raw.metrics.is_some()),
					"set `--metrics` once, before `raw` or after it, not both"
				);
				raw.validate()?;
			}
			if let Command::Import(import) = command
				&& let ImportSource::Testsrc(testsrc) = &import.source
			{
				testsrc.validate()?;
			}
			if let Command::Import(import) = command
				&& import.report.unwrap_or_default()
				&& let Some(reason) = import.source.catalog_refusal()
			{
				anyhow::bail!("--report names a track in the catalog the import builds, but {reason}");
			}
			if let Command::Import(import) = command
				&& let Some(path) = &import.echo_path
			{
				if let Some(reason) = import.source.catalog_refusal() {
					anyhow::bail!("--echo-path solicits feedback in the catalog the import builds, but {reason}");
				}
				// A reader refuses the whole catalog over a path it cannot resolve.
				let broadcast = command.broadcast(&self.moq);
				let rel =
					moq_net::path::Relative::new(path).map_err(|err| anyhow::anyhow!("invalid --echo-path: {err}"))?;
				let broadcast =
					moq_net::Path::new(&broadcast).map_err(|err| anyhow::anyhow!("invalid --broadcast: {err}"))?;
				let Some(prefix) = broadcast.try_resolve(&rel) else {
					anyhow::bail!("--echo-path `{path}` walks above the connection root from broadcast `{broadcast}`");
				};
				// An origin refuses a broadcast no prefix could name, so no viewer could
				// publish its `<NAME>.echo` beneath this.
				let feedback = prefix
					.join(&moq_net::Path::from_static("viewer.echo"))
					.map_err(anyhow::Error::from)
					.and_then(|feedback| Ok(feedback.as_str().parse::<moq_net::Prefix>()?));
				if let Err(err) = feedback {
					anyhow::bail!(
						"--echo-path `{path}` resolves to `{prefix}`, where no viewer can publish its feedback: {err}"
					);
				}
			}
			if let Command::Import(import) = command
				&& import.linger.is_some()
				&& let Some(reason) = import.source.linger_refusal()
			{
				anyhow::bail!("--linger keeps a cleanly ended broadcast up, but {reason}");
			}
			let Command::Export(export) = command else {
				continue;
			};
			export.select.validate()?;
			if let Some(sink) = export.sink.report() {
				anyhow::ensure!(
					export.catalog_format.is_none(),
					"`export {sink}` reads no media, so it takes no --catalog-format"
				);
				anyhow::ensure!(
					export.echo.is_none(),
					"`export {sink}` reads no media to report on; remove --echo"
				);
			}
			if matches!(export.sink, ExportSink::Archive(_)) {
				anyhow::ensure!(
					export.catalog_format.is_none(),
					"`export archive` records every track without reading a catalog, so it takes no --catalog-format"
				);
			}
			if export.echo.is_some() {
				if !matches!(export.sink, ExportSink::Ts(_))
					&& let Some(sink) = export.sink.ignores_shared_selection()
				{
					anyhow::bail!("--echo reports what a container export reads, and `export {sink}` is not one");
				}
				let msf = match export.catalog_format {
					Some(format) => matches!(format, CatalogFormatArg::Msf),
					None => matches!(
						moq_mux::catalog::CatalogFormat::detect(&command.broadcast(&self.moq)),
						Some(moq_mux::catalog::CatalogFormat::Msf)
					),
				};
				anyhow::ensure!(
					!msf,
					"--echo follows the hang catalog's `echo` section, which the MSF catalog does not carry"
				);
			}
			if let ExportSink::Mp4(Recorded { output, .. }) = &export.sink {
				// Refused before anything dials, rather than once the broadcast arrives.
				anyhow::ensure!(
					!output.exists(),
					"--output {} already exists; pick a new file",
					output.display()
				);
			}
			if let ExportSink::Ts(ts) = &export.sink
				&& let Some(url) = &ts.rtp
			{
				let Some(rate) = ts.rtp_rate else {
					anyhow::bail!("--rtp needs --rtp-rate: the multiplex's exact rate, the same on every leg");
				};
				moq_mux::container::ts::rtp::Packetizer::new(rate, 0)?;
				crate::subscribe::rtp_destination(url)?;
				anyhow::ensure!(
					!ts.delay.is_some_and(|delay| Duration::from(delay).is_zero()),
					"--rtp needs a --delay: without one no clock paces the datagrams"
				);
			}
			if matches!(export.sink, ExportSink::H264(_) | ExportSink::H265(_)) {
				anyhow::ensure!(
					export.select.video != Some(crate::subscribe::Mode::Off),
					"--video off leaves nothing for a video elementary stream; pick a container format"
				);
				if let Some(flag) = export.select.audio_flag() {
					anyhow::bail!("a video elementary stream has no audio; remove {flag}");
				}
			}
			match &export.sink {
				ExportSink::Vtt(_) | ExportSink::Subrip(_) => {
					if let Some(flag) = export.select.media_flag() {
						anyhow::bail!("a text sidecar has no video or audio; remove {flag}");
					}
				}
				ExportSink::Mkv(_) => {}
				sink => anyhow::ensure!(
					export.select.text_name.is_none() || sink.ignores_shared_selection().is_some(),
					"--text-name requires `export mkv`, `export vtt` or `export subrip`"
				),
			}
			if let Some(sink) = export.sink.ignores_shared_selection()
				&& let Some(flag) = export.select.flag()
			{
				if matches!(&export.sink, ExportSink::Ts(ts) if !ts.passthrough.unwrap_or_default()) {
					anyhow::bail!("`export ts` takes --track after ts instead of {flag}");
				}
				anyhow::bail!("`export {sink}` can't select renditions; remove {flag}");
			}
		}

		let (mut metrics, mut media) = (Vec::new(), Vec::new());
		for command in &self.stages {
			command.files(&mut metrics, &mut media);
		}
		crate::metrics::check_paths(&metrics, &media)?;

		// One stage is what the CLI has always run, so nothing below can bite.
		if self.stages.len() == 1 {
			return Ok(());
		}

		// Only `import` and `export` share an Origin. The rest own the process: `play`
		// drives a window on the main thread, `transcode` builds its own Origin, `fetch`
		// and `announced` open their own session, and `auth` / `repair` / `devices` never touch the network at all.
		if let Some(command) = self.stages.iter().find(|command| !command.is_stageable()) {
			anyhow::bail!(
				"`{}` must be the only verb; it can't share a process with another `--` stage",
				command.name()
			);
		}

		Ok(())
	}
}

/// Turn a Usage parse result into a [`ParseError`].
///
/// The rendering lives in [`moq_tokio::cli::answer`], shared with moq-relay and
/// moq-bench, which parse more than once for their own reasons. This adds the
/// failure category, which only this crate's callers ask about.
fn parse_error(
	spec: &usage_rs::argv::spec::Spec<'_>,
	root: &usage_rs::Command<'_>,
	argv: &[&OsStr],
	err: usage_rs::Error<'_, '_>,
) -> ParseError {
	let kind = match &err {
		usage_rs::Error::Help { .. } | usage_rs::Error::HelpAll { .. } => ParseErrorKind::DisplayHelp,
		usage_rs::Error::Version { .. } => ParseErrorKind::DisplayVersion,
		usage_rs::Error::UnknownFlag { .. } | usage_rs::Error::UnexpectedArg { .. } => ParseErrorKind::UnknownArgument,
		usage_rs::Error::MissingSubcommand | usage_rs::Error::MissingArgsHelp { .. } => {
			ParseErrorKind::MissingSubcommand
		}
		usage_rs::Error::InvalidValue(_) | usage_rs::Error::InvalidChoice { .. } => ParseErrorKind::ValueValidation,
		_ => ParseErrorKind::Other,
	};
	// Change only the rendered root page. Parsing and completion still use the shared listener.
	let mut flags = spec.root.flags.to_vec();
	for flag in &mut flags {
		let name = flag.flag.longs.first().copied().unwrap_or_default();
		if matches!(
			&err,
			usage_rs::Error::Help { long: false, .. } | usage_rs::Error::MissingArgsHelp { .. }
		) {
			flag.hide_env = true;
			flag.help = match name {
				"broadcast" | "connect" | "connect-token" => flag.help,
				"cluster-lan" => Some("Discover peers on the LAN."),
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
	let mut page = *spec.root;
	page.flags = &flags;
	let mut spec = *spec;
	spec.root = &page;
	ParseError::new(kind, moq_tokio::cli::answer(&spec, root, argv, err).message())
}

/// The MoQ attachment: a relay dial, a server listener, a LAN mesh, or any
/// combination.
///
/// The group is not `required`, because the local verbs (`token`, `devices`) run
/// without a MoQ side. Every verb that does need one calls
/// [`validate`](Self::validate).
///
/// The three transport sections are read as plain fields. [`Invocation`] refuses a
/// released spelling while parsing, so a field left unset here means the command
/// line really did leave it unset.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct MoqSide {
	/// The default broadcast name for every stage that doesn't name its own.
	///
	/// Optional for the point endpoints (stdin/stdout, HLS import, and the
	/// `--connect` dials), which default to the root broadcast at the connection
	/// path; required by the `--listen` endpoints and `hls export`, which bridge one
	/// named broadcast.
	#[usage(long, help_heading = "Connect")]
	pub broadcast: Option<String>,

	/// The released spelling of [`Self::broadcast`].
	#[usage(long = "name", hide = true)]
	name: Option<String>,

	/// The peer to dial (`--connect`, `--connect-token`).
	#[usage(flatten, help_heading = "Connect")]
	pub target: moq_tokio::connect::Target,

	/// How to dial it, and the template cluster dials share (`--connect-bind`, `--connect-tls-*`, ...).
	#[usage(flatten, help_heading = "Connect")]
	pub client: moq_tokio::connect::Config,

	/// MoQ server transport config (`--listen`, `--listen-tcp-bind`,
	/// `--listen-unix-bind`, `--listen-tls-*`).
	#[usage(flatten, help_heading = "Listen")]
	pub server: moq_tokio::listen::Config,

	/// Who a `--listen` endpoint admits: `--auth-url` asks an auth server per
	/// session, `--auth-public` grants anonymous patterns. The same flags as
	/// `moq-relay`; a listener needs exactly one.
	#[usage(flatten, help_heading = "Auth")]
	pub auth: moq_relay::auth::Config,

	/// Clustering config (`--cluster-*`, including LAN). The same flags as
	/// `moq-relay`, so a CLI process and a relay on the same network mesh
	/// through one implementation.
	#[usage(flatten, help_heading = "Cluster")]
	pub cluster: moq_relay::cluster::Config,

	/// QUIC transport tuning (`--quic-*`), shared by the dial and accept sides.
	#[usage(flatten, help_heading = "Tuning")]
	pub quic: moq_tokio::quic::Config,

	/// Drain accepted sessions for up to this long after SIGINT or SIGTERM on Unix, or Ctrl-C,
	/// Ctrl-Break, console close, or system shutdown on Windows; defaults to 10s. Windows may
	/// terminate after about 5s for console close or system shutdown.
	#[usage(long, env = "MOQ_DRAIN_TIMEOUT", help_heading = "Tuning", hide_short_help)]
	pub drain_timeout: Option<moq_tokio::cli::Duration>,
}

impl MoqSide {
	/// Every released spelling this invocation used, across all three sections.
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = self.target.deprecated();
		found.extend(self.client.deprecated());
		found.extend(self.quic.deprecated());
		found.extend(self.server.deprecated());
		found.extend(self.cluster.deprecated());
		if self.name.is_some() {
			found.flag("--name", None, "--broadcast");
		}
		found
	}

	/// The cluster this process publishes and subscribes on, with the driver that
	/// must run for as long as it serves. Built once; the origin is its origin, whose
	/// Hop ID is random per run.
	pub fn cluster(
		&self,
		stages: &[Command],
	) -> anyhow::Result<(moq_relay::cluster::Cluster, moq_relay::cluster::Driver)> {
		self.cluster_with(Self::cache(stages))
	}

	/// [`Self::cluster`] over an explicit cache.
	fn cluster_with(
		&self,
		cache: moq_relay::cache::Config,
	) -> anyhow::Result<(moq_relay::cluster::Cluster, moq_relay::cluster::Driver)> {
		moq_relay::cluster::Cluster::new(
			moq_relay::cluster::Options::new(self.cluster.clone()).with_cache(cache.init()?),
		)
	}

	/// The cache that keeps what `stages` import for at least their `--max-age`, memory
	/// permitting: nobody downstream holds media that no player asked for yet, so this
	/// process has the only copy.
	fn cache(stages: &[Command]) -> moq_relay::cache::Config {
		let max_age = stages.iter().filter_map(|stage| match stage {
			Command::Import(import) => import.max_age.map(std::time::Duration::from),
			_ => None,
		});
		let mut cache = moq_relay::cache::Config::default();
		cache.duration = max_age
			.max()
			.filter(|max_age| *max_age > moq_net::cache::DEFAULT_EXPIRY)
			.map(Into::into);
		cache
	}

	/// Whether `--cluster-lan` asked this process to mesh over the LAN.
	pub fn lan(&self) -> bool {
		self.cluster.lan.enabled()
	}

	/// The server to bind, which the LAN mesh shares with ordinary clients.
	///
	/// `--cluster-lan` needs a listener for peers to dial, so it fills in the two
	/// things the user would otherwise have to spell out: an ephemeral port and a
	/// generated certificate. An explicit `--listen` or `--listen-tls-*` wins, which
	/// is what puts the mesh on the same port and certificate as everything else.
	pub fn server_config(&self) -> moq_tokio::listen::Config {
		let mut config = self.server.clone();
		if self.lan() {
			config
				.bind
				.get_or_insert_with(|| moq_tokio::listen::Bind::Addr("[::]:0".parse().unwrap()));
			if config.tls.generate.is_empty() && config.tls.cert.is_empty() {
				config.tls.generate = vec!["moq-cluster-lan".to_string()];
				config.tcp.tls.get_or_insert(false);
			}
		}
		config
	}

	/// Whether a listener has to be bound at all.
	pub fn serves(&self) -> bool {
		self.server.has_explicit_bind() || self.lan()
	}

	/// Whether a WAN cluster dial is configured (`--cluster-connect` or
	/// `--cluster-api-url`).
	fn cluster_dials(&self) -> bool {
		!self.cluster.connect.is_empty() || self.cluster.api.url.is_some()
	}

	/// Reject a verb that needs the MoQ network but was given no way to reach it.
	/// Stands in for the Usage `required` the `moq` group can't carry, since
	/// `devices` is exempt.
	pub fn validate(&self) -> anyhow::Result<()> {
		self.auth.validate_root()?;
		anyhow::ensure!(
			self.target.url.is_some() || self.serves() || self.cluster_dials(),
			"a MoQ side is required: pass --connect <url> to dial a relay, a --listen option to self-host, --cluster-lan to mesh over the LAN, or --cluster-connect to join a cluster"
		);
		// A listener's cluster dials leave from its socket, so they would ignore the bind.
		anyhow::ensure!(
			!(self.serves()
				&& self.server_config().serves_quic()
				&& (self.cluster_dials() || self.lan())
				&& self.client.bind.is_some()),
			"--connect-bind does not apply to cluster dials, which leave from the listening socket: drop it"
		);
		// Without a listener, the `--connect` client and the cluster's WAN dials each bind
		// `--connect-bind` for QUIC, so a fixed port would collide halfway through startup.
		anyhow::ensure!(
			!(self.target.url.is_some()
				&& self.cluster_dials()
				&& self.client.bind.is_some_and(|bind| bind.port() != 0)),
			"--connect-bind with a fixed port cannot serve both --connect and --cluster-connect / --cluster-api-url, which each bind it: use port 0, or drop --connect (unset MOQ_CONNECT if it supplies the URL)"
		);
		self.cluster.lan.validate()?;
		if self.lan() {
			moq_relay::cluster::Cluster::validate_lan_versions(&self.client, &self.server_config())?;
		}
		// A listener for ordinary clients admits nobody without a decision; a mesh
		// listener alone admits its peers by their LAN credential.
		anyhow::ensure!(
			!(self.server.has_explicit_bind() && self.auth.is_empty()),
			"--listen needs --auth-url or --auth-public"
		);
		if !self.auth.is_empty() {
			self.auth.validate(self.client_ca())?;
		}
		Ok(())
	}

	/// Whether the listener verifies client certificates (`--listen-tls-root`).
	pub fn client_ca(&self) -> bool {
		!self.server.tls.root.is_empty()
	}

	/// The MoQ-side flags one chunk of a command line typed, each once, in order.
	///
	/// A flattened config's flags sit in this struct's table under the keys that
	/// config minted, so the table is the complete list. The chunk already parsed,
	/// so nothing stops the walk early.
	fn given(argv: &[&OsStr]) -> Vec<&'static usage_rs::Flag<'static>> {
		use usage_rs::spec::CommandArgs;

		let mut given: Vec<&'static usage_rs::Flag<'static>> = Vec::new();
		let mut parser = usage_rs::Parser::new(Cli::command(), argv);
		while let Some(Ok(event)) = parser.next_event() {
			if let usage_rs::Event::Flag { flag, .. } = event
				&& <Self as CommandArgs>::COMMAND
					.flags
					.iter()
					.any(|own| own.key == flag.key)
				&& !given.iter().any(|seen| seen.key == flag.key)
			{
				given.push(flag);
			}
		}
		given
	}
}

/// The verb: for `import`/`export` it is also the data direction, the pivot
/// between the MoQ side and the endpoint.
#[derive(usage_rs::Subcommands, Clone)]
pub enum Command {
	/// Route media INTO MoQ from one source.
	Import(Import),
	/// Route media OUT OF MoQ to one sink.
	Export(Export),
	/// Older name for `import`.
	#[usage(hide = true)]
	Publish(Import),
	/// Older name for `export`.
	#[usage(hide = true)]
	Subscribe(Export),
	/// Follow the broadcasts announced on a relay as they start and end.
	Announced(crate::announced::Args),
	/// Write one group of a track to stdout.
	Fetch(crate::fetch::Args),
	/// Finish a recording that a crash or second signal left unfinished.
	Repair(crate::repair::Args),
	/// Play a broadcast in a window, in a terminal, or as audio only.
	Play(crate::play::Args),
	/// Re-encode `--broadcast` into a lower ladder, published next to it and
	/// only encoded while watched (just-in-time).
	#[cfg(feature = "transcode")]
	Transcode(crate::transcode::Args),
	/// Generate, sign, and verify the JWT tokens a relay authenticates with.
	Auth(crate::auth::Args),
	/// Write the shell script that completes this command line.
	Completion(crate::complete::Args),
	/// List the capture devices `import capture` can name.
	#[cfg(feature = "capture")]
	Devices,
}

impl Command {
	/// Every released spelling this stage's own args were parsed from.
	///
	/// The globals are only half the command line: a stage can flatten a
	/// `moq-tokio` config of its own, and `export hls` does. Its TLS section is the
	/// sharp case, because the listener decides whether to serve TLS at all from the
	/// canonical `cert`/`key`/`generate` fields, so a released `--tls-cert` would leave it
	/// serving plaintext rather than reaching the builder that refuses.
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		match self {
			Self::Import(import) => import.deprecated(),
			Self::Publish(import) => {
				let mut found = import.deprecated();
				found.flag("publish", None, "import");
				found
			}
			Self::Export(export) => export.deprecated(),
			Self::Subscribe(export) => {
				let mut found = export.deprecated();
				found.flag("subscribe", None, "export");
				found
			}
			Self::Auth(auth) => auth.deprecated(),
			_ => moq_tokio::cli::Deprecated::default(),
		}
	}

	/// Rewrite a released verb to the current one. The migration is recorded by
	/// [`Self::deprecated`] before this runs.
	fn current(self) -> Self {
		match self {
			Self::Publish(import) => Self::Import(import),
			Self::Subscribe(export) => Self::Export(export),
			other => other,
		}
	}

	/// Collect the metrics files this stage writes, and the media files and directories it reads or writes.
	fn files<'a>(&'a self, metrics: &mut Vec<&'a Path>, media: &mut Vec<&'a Path>) {
		match self {
			Self::Import(import) => {
				metrics.extend(import.metrics.as_deref());
				match &import.source {
					ImportSource::Raw(raw) => {
						metrics.extend(raw.metrics.as_deref());
						media.extend(raw.video_file.as_deref());
						media.extend(raw.audio_file.as_deref());
					}
					ImportSource::Hls(hls) => media.extend(hls.local_playlist()),
					_ => {}
				}
			}
			Self::Export(export) => {
				metrics.extend(export.metrics.as_deref());
				match &export.sink {
					ExportSink::Mp4(Recorded { output, .. }) => media.push(output),
					ExportSink::Hls(hls) => media.extend(hls.output.as_deref()),
					_ => {}
				}
			}
			Self::Play(play) => {
				metrics.extend(play.metrics.as_deref());
				media.extend(play.output_video.as_deref());
				media.extend(play.output_audio.as_deref());
			}
			_ => {}
		}
	}

	/// The verb as typed, for error messages.
	pub fn name(&self) -> &'static str {
		match self {
			Self::Import(_) | Self::Publish(_) => "import",
			Self::Export(_) | Self::Subscribe(_) => "export",
			Self::Announced(_) => "announced",
			Self::Fetch(_) => "fetch",
			Self::Repair(_) => "repair",
			Self::Play(_) => "play",
			#[cfg(feature = "transcode")]
			Self::Transcode(_) => "transcode",
			Self::Auth(_) => "auth",
			Self::Completion(_) => "completion",
			#[cfg(feature = "capture")]
			Self::Devices => "devices",
		}
	}

	/// Whether this verb can share a process (and an Origin) with other stages.
	pub fn is_stageable(&self) -> bool {
		matches!(
			self,
			Self::Import(_) | Self::Export(_) | Self::Publish(_) | Self::Subscribe(_)
		)
	}

	/// The broadcast this stage names, falling back to the process-wide `--broadcast`.
	///
	/// Empty means the root broadcast: MoQ names each broadcast by the connection
	/// path plus any explicit `--broadcast`, so an unset name is the connection path
	/// itself.
	pub fn broadcast(&self, moq: &MoqSide) -> String {
		let stage = match self {
			Self::Import(import) | Self::Publish(import) => import.broadcast.as_deref(),
			Self::Export(export) | Self::Subscribe(export) => export.broadcast.as_deref(),
			_ => None,
		};

		stage.or(moq.broadcast.as_deref()).unwrap_or_default().to_string()
	}
}

// ------------------------------------------------------------------ import

/// import = one source -> MoQ.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Import {
	/// The broadcast this stage publishes, overriding the process-wide `--broadcast`.
	///
	/// Required when a process imports more than one broadcast; a single stage can
	/// keep naming it before the verb.
	#[usage(long)]
	pub broadcast: Option<String>,

	/// The released spelling of [`Self::broadcast`].
	#[usage(long = "name", hide = true)]
	name: Option<String>,

	/// How long a superseded group of the published media and catalog tracks stays fresh, e.g.
	/// "30s" or "5s". Defaults to 30s.
	///
	/// A freshness bound, not a delivery one: it never makes a subscriber play further behind
	/// live, it caps how far back a FETCH can still reach (and how long a subscriber may ask to
	/// wait for a late group). The default suits a segmented egress such as HLS, which may only
	/// advertise segments that are still fetchable; lower it when nothing reads history. Above
	/// 30s, this process also caches groups nobody reads for that long, memory permitting. The
	/// catalog shares the bound so a reader playing behind live still receives its updates.
	#[usage(long)]
	pub max_age: Option<moq_tokio::cli::Duration>,

	/// How long a cleanly ended broadcast stays up, counted from its end, e.g. "30s"; "0s"
	/// closes it at once. Defaults to 30s.
	///
	/// Subscribers already reading get the tail either way; this serves one that arrives after
	/// the end, such as a player that read the final catalog late. A clean end is stdin EOF, an
	/// RTMP unpublish or completed play, the end of an SRT stream, a WHIP `DELETE`, a clean WebRTC
	/// peer close, an HLS playlist's `EXT-X-ENDLIST`, the end of `import raw`'s
	/// `--video-file`/`--audio-file`, or `import testsrc`'s `--duration`. A failure or Ctrl-C closes it at once.
	#[usage(long)]
	pub linger: Option<moq_tokio::cli::Duration>,

	/// The released spelling of [`Self::max_age`].
	#[usage(long = "latency-max", hide = true)]
	latency_max: Option<moq_tokio::cli::Duration>,

	/// Name a media report track in the catalog's `stats` section and fill it with what each
	/// track has written, about once a second while subscribed. Available on media imports that build a catalog.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub report: Option<bool>,

	/// Write versioned newline-delimited metrics for this import.
	#[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath, extensions("ndjson"))]
	pub metrics: Option<std::path::PathBuf>,

	/// Solicit viewer feedback in the catalog: `export --echo <NAME>` publishes `<NAME>.echo`
	/// under this prefix, resolved against the broadcast like a relative URL (`viewers` from
	/// `room/event` is `room/viewers`). Available on media imports that build a catalog.
	///
	/// Deprecated: 0.23.0 replaces `.echo` broadcasts with feedback over `LISTEN`/`PUBLISH`.
	#[usage(long, value_name = "PATH")]
	pub echo_path: Option<String>,

	/// The single source feeding the Origin.
	#[usage(subcommand)]
	pub source: ImportSource,
}

impl Import {
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.name.is_some() {
			found.flag("--name", None, "--broadcast");
		}
		if self.latency_max.is_some() {
			found.flag("--latency-max", None, "--max-age");
		}
		if let ImportSource::Rtc(_) = &self.source {
			found.flag("import rtc", None, "import webrtc");
		}
		#[cfg(feature = "capture")]
		if let ImportSource::Capture(capture) = &self.source {
			found.extend(capture.deprecated());
		}
		found
	}
}

/// The single source feeding the Origin on an import. The container formats read
/// from stdin; the gateways bridge another protocol.
#[derive(usage_rs::Subcommands, Clone)]
pub enum ImportSource {
	/// Raw H.264 Annex B elementary stream from stdin.
	H264,
	/// Fragmented MP4 / CMAF from stdin.
	Fmp4(Fmp4Import),
	/// Regular or fragmented MP4 from stdin, with its `moov` before or after its media. One with
	/// its `moov` last is refused past 64 MiB of media; `ffmpeg -movflags +faststart` moves it.
	Mp4,
	/// MPEG-TS from stdin.
	Ts(TsImport),
	/// FLV / RTMP container from stdin.
	Flv,
	/// Follow a remote live HLS / LL-HLS playlist (http/https URL or local file) into MoQ.
	Hls(crate::hls::ImportArgs),
	/// RTMP: pull a remote play (`--connect`) or accept incoming publishes (`--listen`).
	Rtmp(crate::rtmp::Args),
	/// SRT: pull a remote stream (`--connect`) or accept incoming publishes (`--listen`).
	Srt(crate::srt::ImportArgs),
	/// RTSP: pull an IP camera's stream (`--connect`), reconnecting on failure.
	Rtsp(crate::rtsp::ImportArgs),
	/// WebRTC: WHEP client pulling a remote (`--connect`) or WHIP server accepting publishes (`--listen`).
	Webrtc(crate::webrtc::Args),
	/// Older name for `webrtc`.
	#[usage(hide = true)]
	Rtc(crate::webrtc::Args),
	/// Replay a recording from an object store, serving its groups on demand.
	Archive(crate::archive::ImportArgs),
	/// Capture a local source (camera, display, window, app, microphone) and
	/// encode natively. Run `moq devices` to list them.
	#[cfg(feature = "capture")]
	Capture(crate::publish::CaptureArgs),
	/// Pace raw YUV4MPEG2 (`.y4m`) and/or 48 kHz WAV (`.wav`) files into the
	/// native encoders in real time.
	Raw(crate::publish::RawArgs),
	/// Generate and encode a test pattern: moving color bars, a UTC clock, a frame counter, and
	/// a beep every second. Needs no file, device, or FFmpeg.
	Testsrc(crate::publish::TestsrcArgs),
}

impl ImportSource {
	/// Whether this source expands one configured broadcast into numbered program broadcasts.
	pub(crate) fn is_program_all(&self) -> bool {
		match self {
			Self::Ts(args) => args.program == Some(TsProgram::All),
			Self::Srt(args) => args.program == Some(TsProgram::All),
			_ => false,
		}
	}

	/// The stdin container format, when this source is one of the container formats.
	pub fn stdin_format(&self) -> Option<PublishFormat> {
		Some(match self {
			Self::H264 => PublishFormat::H264,
			Self::Fmp4(args) => PublishFormat::Fmp4 {
				cmaf: args.cmaf.unwrap_or_default(),
			},
			Self::Mp4 => PublishFormat::Mp4,
			Self::Ts(args) if args.passthrough.unwrap_or_default() => PublishFormat::TsPassthrough {
				pcr_pid: args.pcr_pid.map(|pid| pid.0),
			},
			Self::Ts(args) => PublishFormat::Ts {
				program: args.program.and_then(TsProgram::number),
			},
			Self::Flv => PublishFormat::Flv,
			_ => return None,
		})
	}

	/// Whether this source runs a local encode pipeline (`capture`, `raw`, or `testsrc`) rather than a gateway.
	pub(crate) fn is_local_encode(&self) -> bool {
		#[cfg(feature = "capture")]
		if matches!(self, Self::Capture(_)) {
			return true;
		}
		matches!(self, Self::Raw(_) | Self::Testsrc(_))
	}

	/// Why this source cannot add a section to its published catalog.
	fn catalog_refusal(&self) -> Option<&'static str> {
		match self {
			Self::Ts(args) if args.program == Some(TsProgram::All) => {
				Some("`import ts --program all` builds a catalog per program")
			}
			Self::Archive(_) => Some("the archive replays the recorded catalog verbatim"),
			_ => None,
		}
	}

	/// Why `--linger` can't apply to this source, or `None` when it can: only a source with a
	/// clean end has a finished broadcast to keep up.
	fn linger_refusal(&self) -> Option<&'static str> {
		match self {
			// Every run is followed by a redial publishing the next one, so a run's end is not
			// the end of the content, and its finished catalog would tell readers to stop.
			Self::Rtsp(_) => Some("`import rtsp` redials after every session, so a run's end is not the content's"),
			Self::Archive(_) => Some("`import archive` serves its recording until stopped"),
			#[cfg(feature = "capture")]
			Self::Capture(_) => Some("`import capture` has no clean end"),
			Self::Raw(raw) if raw.looping.unwrap_or_default() => Some("`import raw --loop` has no clean end"),
			Self::Testsrc(testsrc) if testsrc.duration.is_none() => {
				Some("`import testsrc` without `--duration` has no clean end")
			}
			Self::Raw(_) | Self::Testsrc(_) => None,
			Self::H264
			| Self::Fmp4(_)
			| Self::Mp4
			| Self::Ts(_)
			| Self::Flv
			| Self::Hls(_)
			| Self::Rtmp(_)
			| Self::Srt(_)
			| Self::Webrtc(_)
			| Self::Rtc(_) => None,
		}
	}
}

/// The fMP4 stdin container: whether to unwrap its fragments.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Fmp4Import {
	/// Publish each fragment whole as CMAF instead of splitting it into one frame per sample.
	/// Keeps the source's exact sample timing, but every player has to parse ISO BMFF.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub cmaf: Option<bool>,
}

/// The MPEG-TS stdin container: which programs of a multiplex to publish.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct TsImport {
	/// Import one program of a multi-program stream, by its PAT program number, or `all` to
	/// publish each program as its own broadcast (`event.hang` becomes `event/1.hang`,
	/// `event/2.hang`, ...). Without it, a stream carrying more than one program is refused.
	#[usage(long)]
	pub program: Option<TsProgram>,

	/// Publish the multiplex whole instead of demultiplexing it: every 188-byte packet verbatim,
	/// on one track the catalog's `mpegts` section names. Scrambled streams, private PIDs, and the
	/// PSI and SI ride through as authored. Bytes before the first group are dropped.
	#[usage(long, conflicts = "--program", value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub passthrough: Option<bool>,

	/// Pace `--passthrough` on this PID's PCR rather than the `PCR_PID` of the PAT's first
	/// program. Decimal, or hex with `0x`.
	#[usage(long, requires = "--passthrough")]
	pub pcr_pid: Option<TsPid>,
}

/// A TS PID in decimal or `0x` hex, excluding PAT and null packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TsPid(pub u16);

impl std::str::FromStr for TsPid {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		let parsed = match arg.strip_prefix("0x").or_else(|| arg.strip_prefix("0X")) {
			Some(hex) => u16::from_str_radix(hex, 16),
			None => arg.parse(),
		};
		match parsed {
			Ok(pid @ 0x0001..=0x1ffe) => Ok(Self(pid)),
			Ok(pid) => Err(format!("PID {pid:#06x} is reserved, expected 0x0001..=0x1ffe")),
			Err(_) => Err(format!("expected a PID, got `{arg}`")),
		}
	}
}

/// One `export ts --track` alternative.
#[derive(Clone)]
struct TsTrack(TrackFilter);

impl std::str::FromStr for TsTrack {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		if let Some(name) = arg.strip_prefix("name=") {
			if name.is_empty() {
				return Err("expected a track name after name=".into());
			}
			return Ok(Self(TrackFilter::Name(name.into())));
		}
		if let Some(pid) = arg.strip_prefix("pid=") {
			return Ok(Self(TrackFilter::Pid(pid.parse::<TsPid>()?.0)));
		}
		let kind = |value| match value {
			"video" => Ok(TrackKind::Video),
			"audio" => Ok(TrackKind::Audio),
			"scte35" => Ok(TrackKind::Scte35),
			"teletext" => Ok(TrackKind::Teletext),
			_ => Err(format!(
				"invalid --track '{arg}', expected video, audio, scte35, teletext, lang=CODE, KIND:lang=CODE, pid=PID or name=NAME"
			)),
		};
		let (kind, code) = if let Some(code) = arg.strip_prefix("lang=") {
			(None, code)
		} else if let Some((prefix, code)) = arg.split_once(":lang=") {
			(Some(kind(prefix)?), code)
		} else {
			return Ok(Self(TrackFilter::Kind(kind(arg)?)));
		};
		if !(2..=3).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
			return Err(format!("expected a two- or three-letter ISO 639 code, got '{code}'"));
		}
		Ok(Self(TrackFilter::Language {
			kind,
			code: code.into(),
		}))
	}
}

/// An `import ts --program` or `import srt --program` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TsProgram {
	/// The program with this PAT program number.
	One(u16),
	/// Every program, each as its own broadcast.
	All,
}

impl TsProgram {
	/// The single program selected, `None` for `all`.
	fn number(self) -> Option<u16> {
		match self {
			Self::One(program) => Some(program),
			Self::All => None,
		}
	}
}

impl std::str::FromStr for TsProgram {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		match arg {
			"all" => Ok(Self::All),
			_ => match arg.parse() {
				Ok(0) => Err("program 0 is the network PID, not a program".to_string()),
				Ok(program) => Ok(Self::One(program)),
				Err(_) => Err(format!("expected a program number or `all`, got `{arg}`")),
			},
		}
	}
}

// ------------------------------------------------------------------ export

/// export = MoQ -> one sink.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Export {
	/// The broadcast this stage subscribes to, overriding the process-wide `--broadcast`.
	///
	/// Required when a process exports more than one broadcast; a single stage can
	/// keep naming it before the verb.
	#[usage(long)]
	pub broadcast: Option<String>,

	/// The released spelling of [`Self::broadcast`].
	#[usage(long = "name", hide = true)]
	name: Option<String>,

	/// Catalog format to read for track discovery (default: detect from the broadcast suffix).
	#[usage(long = "catalog-format", value_enum)]
	pub catalog_format: Option<CatalogFormatArg>,

	/// Rendition selection (`--video-name`, `--audio off`, ...), refused by sinks that don't apply it.
	#[usage(flatten)]
	pub select: SelectArgs,

	/// Publish feedback where the broadcast's catalog solicits it: a `<NAME>.echo` broadcast
	/// under the catalog's `echo` path, reporting what each rendition this export reads has
	/// received. One path segment, not starting with `.`. Container exports to stdout or
	/// `--rtp` only.
	///
	/// Deprecated: 0.23.0 replaces `.echo` broadcasts with feedback over `LISTEN`/`PUBLISH`.
	#[usage(long, value_name = "NAME")]
	pub echo: Option<crate::report::EchoName>,

	/// Write versioned newline-delimited metrics for this export.
	#[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath, extensions("ndjson"))]
	pub metrics: Option<std::path::PathBuf>,

	/// The single sink draining the Origin.
	#[usage(subcommand)]
	pub sink: ExportSink,
}

impl Export {
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.name.is_some() {
			found.flag("--name", None, "--broadcast");
		}
		match &self.sink {
			ExportSink::Fmp4(args) => found.extend(args.container.deprecated()),
			ExportSink::Mp4(args) => found.extend(args.fragmented.container.deprecated()),
			ExportSink::Mkv(args) => found.extend(args.container.deprecated()),
			ExportSink::Ts(args) => found.extend(args.deprecated()),
			ExportSink::Flv(args) => found.extend(args.deprecated()),
			ExportSink::H264(args) | ExportSink::H265(args) | ExportSink::Vtt(args) | ExportSink::Subrip(args) => {
				found.extend(args.deprecated())
			}
			ExportSink::Rtmp(rtmp) => found.extend(rtmp.deprecated()),
			ExportSink::Hls(hls) => found.extend(hls.deprecated()),
			ExportSink::Rtc(_) => found.flag("export rtc", None, "export webrtc"),
			_ => {}
		}
		found
	}
}

/// The single sink draining the Origin on an export. The container formats write
/// to stdout, except `mp4`, which records to a file; the gateways bridge another protocol.
#[derive(usage_rs::Subcommands, Clone)]
pub enum ExportSink {
	/// Fragmented MP4 / CMAF to stdout.
	Fmp4(Fragmented),
	/// Regular MP4 recorded to a file, which plays as fragmented MP4 if the recording is cut short.
	Mp4(Recorded),
	/// Matroska / WebM to stdout.
	Mkv(BufferedFragmented),
	/// MPEG-TS to stdout.
	Ts(Transport),
	/// FLV / RTMP container to stdout.
	Flv(Buffered),
	/// H.264 Annex-B elementary stream to stdout.
	H264(Container),
	/// H.265 Annex-B elementary stream to stdout.
	H265(Container),
	/// One text rendition as a WebVTT file to stdout.
	Vtt(Container),
	/// One text rendition as a SubRip (`.srt`) file to stdout.
	Subrip(Container),
	/// Serve HLS over HTTP (LL-HLS with `--low-latency`).
	Hls(crate::hls::ExportArgs),
	/// RTMP: push to a remote (`--connect`) or serve plays (`--listen`).
	Rtmp(crate::rtmp::ExportArgs),
	/// SRT: push to a remote (`--connect`) or serve requests (`--listen`).
	Srt(crate::srt::ExportArgs),
	/// WebRTC: WHIP client pushing to a remote (`--connect`) or WHEP server serving plays (`--listen`).
	Webrtc(crate::webrtc::Args),
	/// Older name for `webrtc`.
	#[usage(hide = true)]
	Rtc(crate::webrtc::Args),
	/// Record every broadcast announced under `--broadcast` into an object store.
	Archive(crate::archive::ExportArgs),
	/// Write the broadcast's media reports (`import --report`) to stdout as JSON lines.
	Report,
	/// Write the grade of the broadcast's media reports (`import --report`) to stdout as JSON lines.
	Health,
	/// Write the feedback of every `.echo` broadcast under `--broadcast` to stdout as JSON lines.
	///
	/// Deprecated: 0.23.0 replaces `.echo` broadcasts with feedback over `LISTEN`/`PUBLISH`.
	Echo,
}

impl ExportSink {
	/// Sinks that ignore the shared rendition flags. TS selects streams with its own --track.
	fn ignores_shared_selection(&self) -> Option<&'static str> {
		Some(match self {
			Self::Fmp4(_)
			| Self::Mp4(_)
			| Self::Mkv(_)
			| Self::Flv(_)
			| Self::H264(_)
			| Self::H265(_)
			| Self::Vtt(_)
			| Self::Subrip(_) => return None,
			Self::Ts(_) => "ts",
			Self::Hls(_) => "hls",
			Self::Rtmp(_) => "rtmp",
			Self::Srt(_) => "srt",
			Self::Webrtc(_) | Self::Rtc(_) => "webrtc",
			Self::Archive(_) => "archive",
			Self::Report => "report",
			Self::Health => "health",
			Self::Echo => "echo",
		})
	}

	/// The report sink's name: these read no media, so they skip catalog discovery.
	fn report(&self) -> Option<&'static str> {
		match self {
			Self::Report => Some("report"),
			Self::Health => Some("health"),
			Self::Echo => Some("echo"),
			_ => None,
		}
	}

	/// Whether this sink writes to stdout (the container formats but `mp4` and `ts --rtp`, and the
	/// report sinks).
	pub fn is_stdout(&self) -> bool {
		match self {
			Self::Fmp4(_)
			| Self::Mkv(_)
			| Self::Flv(_)
			| Self::H264(_)
			| Self::H265(_)
			| Self::Vtt(_)
			| Self::Subrip(_) => true,
			Self::Ts(args) => args.rtp.is_none(),
			_ => self.report().is_some(),
		}
	}

	/// Resolve a container export, leaving gateways and reports to their own handlers.
	pub fn subscribe(&self, catalog: Option<CatalogFormatArg>, select: SelectArgs) -> Option<SubscribeArgs> {
		let mode = match self {
			Self::Fmp4(args) => ExportMode::Fmp4 {
				max_delay: args.container.max_delay.map(Into::into),
				fragment_duration: args.fragment_duration.map(Into::into),
			},
			Self::Mp4(args) => ExportMode::Mp4 {
				output: args.output.clone(),
				max_delay: args.fragmented.container.max_delay.map(Into::into),
				fragment_duration: args.fragmented.fragment_duration.map(Into::into),
			},
			Self::Mkv(args) => ExportMode::Mkv {
				delay: args.container.delay.map(Into::into),
				fragment_duration: args.fragment_duration.map(Into::into),
			},
			Self::Ts(args) => ExportMode::Ts {
				delay: args.delay.map(Into::into),
				follow: args.follow.into(),
				stitch: args.stitch.unwrap_or_default(),
				mode: if args.passthrough.unwrap_or_default() {
					TsMode::Passthrough {
						rtp: args.rtp.clone().map(|destination| RtpArgs {
							destination,
							rate: args.rtp_rate.expect("validated --rtp-rate"),
							ssrc: args.ssrc,
						}),
					}
				} else {
					TsMode::Semantic {
						mux_rate: args.mux_rate,
						tracks: args.tracks.iter().map(|filter| filter.0.clone()).collect(),
					}
				},
			},
			Self::Flv(args) => ExportMode::Flv {
				delay: args.delay.map(Into::into),
			},
			Self::H264(args) => ExportMode::AnnexB {
				codec: AnnexBCodec::H264,
				max_delay: args.max_delay.map(Into::into),
			},
			Self::H265(args) => ExportMode::AnnexB {
				codec: AnnexBCodec::H265,
				max_delay: args.max_delay.map(Into::into),
			},
			Self::Vtt(args) => ExportMode::Text {
				format: TextFormat::Vtt,
				max_delay: args.max_delay.map(Into::into),
			},
			Self::Subrip(args) => ExportMode::Text {
				format: TextFormat::Subrip,
				max_delay: args.max_delay.map(Into::into),
			},
			_ => return None,
		};
		Some(SubscribeArgs { mode, catalog, select })
	}
}

/// Staleness options for the sinks without a fixed release delay.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Container {
	/// Join live instead, skipping a group once it falls this far behind the live edge (e.g. `500ms`,
	/// `1s`). Omit it to read from the start: a whole recording, or a live broadcast from the oldest
	/// group still held, writing each track up to where the catalog stopped listing it.
	#[usage(long)]
	pub max_delay: Option<moq_tokio::cli::Duration>,

	/// The released spelling of [`Self::max_delay`].
	#[usage(long = "max-age", hide = true)]
	max_age: Option<moq_tokio::cli::Duration>,

	/// The released spelling of [`Self::max_delay`], before `--max-age`.
	#[usage(long = "latency-max", hide = true)]
	latency_max: Option<moq_tokio::cli::Duration>,
}

impl Container {
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.max_age.is_some() {
			found.flag("--max-age", None, "--max-delay");
		}
		if self.latency_max.is_some() {
			found.flag("--latency-max", None, "--max-delay");
		}
		found
	}
}

/// A stdout container with a fixed release delay.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Buffered {
	/// Join live instead, writing each frame this long after its decode time (e.g. `500ms`); frames
	/// a stall made late are dropped, while a source that pauses past it re-anchors the output a
	/// delay behind its frames after the pause. The same delay bounds source staleness, and it must
	/// exceed the `delay` and `jitter` the source's catalog declares: a source sent in bursts, such as
	/// HLS segments, needs more than a segment. Zero writes each frame as soon as it is read and
	/// drops none as late, but still skips a stalled group once a newer one is ready.
	/// Omit it to read from the start unpaced: a whole recording, or a live broadcast from the oldest
	/// group still held.
	#[usage(long)]
	pub delay: Option<moq_tokio::cli::Duration>,
	/// An older spelling of the staleness setting.
	#[usage(long = "max-age", hide = true)]
	max_age: Option<moq_tokio::cli::Duration>,
	/// An older spelling of the staleness setting.
	#[usage(long = "latency-max", hide = true)]
	latency_max: Option<moq_tokio::cli::Duration>,
}

impl Buffered {
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		for (present, flag) in [
			(self.max_age.is_some(), "--max-age"),
			(self.latency_max.is_some(), "--latency-max"),
		] {
			if present {
				found.flag(flag, None, "--delay");
			}
		}
		found
	}
}

/// A buffered Matroska output with an optional cluster cap.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct BufferedFragmented {
	#[usage(flatten)]
	pub container: Buffered,
	/// Cap the output cluster duration (e.g. `2s`); defaults to video GOPs.
	#[usage(long)]
	pub fragment_duration: Option<moq_tokio::cli::Duration>,
}

/// The MPEG-TS stdout container.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Transport {
	/// How far behind the source the output runs (e.g. `2s`), like an SRT receiver's latency,
	/// including how far ahead of its decode time each frame is sent. A frame a stall made later
	/// than this is dropped (a source that pauses past it re-anchors the output instead), and a
	/// stalled group is skipped once it falls this far behind the newest content.
	/// Omit it to wait as long as the source needs: 1s past the largest `delay` and `jitter` its
	/// catalog declares, so a source sent in bursts, such as HLS segments, goes out whole.
	/// `--passthrough` waits 1s.
	#[usage(long)]
	pub delay: Option<moq_tokio::cli::Duration>,

	/// How long to wait for the same publisher identity, or with `--stitch` a replacement, to
	/// come back once the broadcast ends (e.g. `10s`), then carry on with the same stream.
	/// Zero follows only an identity already serving. A replacement exits 1 unless `--stitch` is
	/// passed. A failure other than the publisher leaving exits at once.
	#[usage(long, default = "0s")]
	pub follow: moq_tokio::cli::Duration,

	/// Follow another publisher identity that replaces the broadcast, as a full program switch:
	/// a new PMT from its catalog, flagged as a break on every PID.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub stitch: Option<bool>,

	/// Subscribe to matching streams. Repeat for a union. By default take all video and data
	/// and automatically selectable audio. Only a name, language or PID selects opt-in audio.
	/// Program SI stays.
	/// Use video, audio, scte35, teletext, pid=501 (or pid=0x1f5), name=TRACK, lang=eng
	/// or KIND:lang=eng. Match the source code ignoring case. TS descriptors use three
	/// letters. An audio rendition can also carry a two-letter language code.
	/// The first catalog must match. Later catalogs can add or remove matches.
	#[usage(long = "track", value_name = "FILTER", conflicts = "--passthrough")]
	tracks: Vec<TsTrack>,

	/// Pad the output with null packets to this constant rate, in bits per second.
	/// With --track the default is unpadded. Otherwise use the rate recorded from a constant-rate
	/// source (`mpegts.muxRate`), plus 60,160 b/s (a packet every 25 ms slot) for
	/// the export's own clock and framing, and below 50 ms of `--delay` at least two
	/// AAC frames a slot. Use 0 to leave the output unpadded, even with a catalog rate.
	/// Catalog-driven padding is capped at about 213.7 Mb/s by default. Padded rates must be
	/// greater than 60,160 b/s and at most 1,000,000,000 b/s, and one under 120,320 b/s (two
	/// packets a slot) pads to that.
	#[usage(long)]
	pub mux_rate: Option<u64>,

	/// Write the multiplex an `import ts --passthrough` published back out byte-identical,
	/// paced on its own PCR, `--delay` behind it. Packets a stall made later than that are
	/// dropped, leaving a continuity error. `--stitch` carries on with a replacement's
	/// packets verbatim from its first group, behind added packets that declare the
	/// seam on each PID buffered across it.
	#[usage(long, conflicts("--mux-rate"), value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub passthrough: Option<bool>,

	/// Send `--passthrough`'s multiplex as RTP (RFC 2250) to `udp://HOST:PORT` instead of
	/// stdout, for an SMPTE ST 2022-7 pair: seven packets a datagram, numbered and stamped by
	/// their place on the source's PCR at `--rtp-rate`, so exports of one constant-rate source
	/// through independent importers and relays send the same datagrams. A datagram the export
	/// cannot place as its partner does, at a join, a loss or a clock break, is withheld. Each
	/// goes out about 125 ms after the time of its last packet, the most a PCR interval runs with
	/// margin for a late run; one already past that when the PCRs confirm it, as while the export
	/// anchors, is withheld. A PCR stepping back, as a looped playout does, jumps the sequence
	/// numbers and timestamps back alike on every leg. Every
	/// leg needs the same `--rtp-rate` and `--ssrc` and a wall clock within a minute of the
	/// others', from which each counts the PCR's wraps.
	#[usage(long, value_name = "URL", requires = "--passthrough")]
	pub rtp: Option<String>,

	/// The exact constant rate of the multiplex, in bits per second, at which `--rtp` places its
	/// packets on the PCR. The export fails once the PCRs show it runs at another.
	#[usage(long, requires = "--rtp")]
	pub rtp_rate: Option<u64>,

	/// The SSRC `--rtp` sends under. Defaults to an FNV-1a hash of the broadcast's path from the
	/// relay's root, `--connect`'s URL path as written, percent-encoding included, joined with
	/// `--broadcast`: alike on every leg naming that broadcast by the same path. Legs reaching it
	/// by different paths, such as through relay grants mounting it under different roots, must
	/// set the same `--ssrc`.
	#[usage(long, requires = "--rtp")]
	pub ssrc: Option<u32>,

	/// The released spelling of [`Self::follow`].
	#[usage(long = "linger", hide = true)]
	linger: Option<moq_tokio::cli::Duration>,

	/// The released spelling of [`Self::delay`].
	#[usage(long = "max-age", hide = true)]
	max_age: Option<moq_tokio::cli::Duration>,

	/// The released spelling of [`Self::delay`], before `--max-age`.
	#[usage(long = "latency-max", hide = true)]
	latency_max: Option<moq_tokio::cli::Duration>,
}

impl Transport {
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		const BEHIND: &str = "it also sets how far behind the source the output runs";
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.max_age.is_some() {
			found.changed("--max-age", None, "--delay", BEHIND);
		}
		if self.latency_max.is_some() {
			found.changed("--latency-max", None, "--delay", BEHIND);
		}
		if self.linger.is_some() {
			found.flag("--linger", None, "--follow");
		}
		found
	}
}

/// A regular MP4 recording.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Recorded {
	#[usage(flatten)]
	pub fragmented: Fragmented,

	/// The file to record to, which must not exist yet. It plays as fragmented MP4 while
	/// recording; the broadcast's end or the first platform shutdown signal finishes it as a regular
	/// MP4, and a second signal exits at once, leaving it fragmented for `moq repair mp4`.
	#[usage(long, value_name = "FILE", value_hint = usage_rs::ValueHint::FilePath)]
	pub output: PathBuf,
}

/// The fMP4 stdout container with a fragment cap.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Fragmented {
	#[usage(flatten)]
	pub container: Container,

	/// Cap the output fragment/cluster duration (e.g. `2s`).
	/// Defaults to publisher groups.
	#[usage(long)]
	pub fragment_duration: Option<moq_tokio::cli::Duration>,
}

#[cfg(test)]
mod retention_test;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod metrics_test;
