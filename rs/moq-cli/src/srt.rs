//! SRT endpoints. Like RTMP, listeners are directional: an import listener
//! accepts publishes only, an export listener serves requests only.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use moq_srt::{Encryption, Export, Import, ImportMode, KeySize, Passphrase, Server};
use moq_tokio::RedactedUrl;
use url::Url;

use crate::args::TsProgram;
use crate::moq::{ImportTarget, notify_ready};

/// AES key length in bytes for encrypted SRT (`16`, `24`, or `32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PbKeyLen(pub KeySize);

impl std::str::FromStr for PbKeyLen {
	type Err = &'static str;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		match value {
			"16" => Ok(Self(KeySize::Aes128)),
			"24" => Ok(Self(KeySize::Aes192)),
			"32" => Ok(Self(KeySize::Aes256)),
			_ => Err("SRT pbkeylen must be 16, 24, or 32"),
		}
	}
}

/// SRT endpoint args: exactly one of `--connect` (dial) / `--listen` (bind).
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(group("srt-mode", required))]
pub struct Args {
	/// Dial `srt://host:port?streamid=...`.
	#[usage(name = "srt-connect", long = "connect", value_name = "URL", group = "srt-mode")]
	pub connect: Option<Url>,

	/// Bind an SRT listener, bridging the single `--broadcast` (the SRT stream id
	/// is accepted but not used for routing).
	#[usage(name = "srt-listen", long = "listen", value_name = "ADDR", group = "srt-mode")]
	pub listen: Option<SocketAddr>,

	/// Encrypt SRT with a shared passphrase (10 to 79 bytes).
	#[usage(long, env = "MOQ_SRT_PASSPHRASE")]
	pub passphrase: Option<Passphrase>,

	/// AES key length in bytes: 16 (AES-128, default), 24 (AES-192), or 32 (AES-256).
	/// `--connect` encrypts with it; `--listen` refuses callers with a shorter key.
	/// Requires a passphrase.
	#[usage(long, env = "MOQ_SRT_PBKEYLEN", choices("16", "24", "32"))]
	pub pbkeylen: Option<PbKeyLen>,

	/// Requested SRT latency in both directions. Export uses the larger of this and
	/// the receiver's requested latency. Only remuxing needs at least a second.
	#[usage(long, default = "500ms")]
	pub latency: moq_tokio::cli::Duration,
}

impl Args {
	/// Resolve encryption settings from the environment and `--connect` URL query before starting
	/// any stage, even ones preceding this dial.
	pub fn resolve_encryption(&mut self) -> anyhow::Result<()> {
		// Usage treats a non-Unicode environment value as absent. Never let that select plaintext
		// or silently fall back to the default key size.
		anyhow::ensure!(
			std::env::var_os("MOQ_SRT_PASSPHRASE").is_none_or(|value| value.to_str().is_some()),
			"MOQ_SRT_PASSPHRASE must be valid UTF-8"
		);
		anyhow::ensure!(
			std::env::var_os("MOQ_SRT_PBKEYLEN").is_none_or(|value| value.to_str().is_some()),
			"MOQ_SRT_PBKEYLEN must be valid UTF-8"
		);
		if let Some(url) = &self.connect {
			for (key, value) in url.query_pairs() {
				match key.as_ref() {
					"passphrase" => {
						anyhow::ensure!(
							self.passphrase.is_none(),
							"set the SRT passphrase only once via --passphrase, MOQ_SRT_PASSPHRASE or the URL"
						);
						self.passphrase = Some(value.parse()?);
					}
					"pbkeylen" => {
						anyhow::ensure!(
							self.pbkeylen.is_none(),
							"set the SRT key length only once via --pbkeylen, MOQ_SRT_PBKEYLEN or the URL"
						);
						self.pbkeylen = Some(value.parse().map_err(anyhow::Error::msg)?);
					}
					_ => {}
				}
			}
		}
		if self.pbkeylen.is_some() {
			anyhow::ensure!(
				self.passphrase.is_some(),
				"SRT --pbkeylen / MOQ_SRT_PBKEYLEN / pbkeylen requires a passphrase"
			);
		}
		Ok(())
	}

	/// Build the library encryption config from the resolved passphrase and key length.
	pub fn encryption(&self) -> Option<Encryption> {
		self.passphrase.clone().map(|passphrase| {
			let mut encryption = Encryption::new(passphrase);
			if let Some(pbkeylen) = self.pbkeylen {
				encryption.key_size = pbkeylen.0;
			}
			encryption
		})
	}
}

/// SRT import args: the endpoint, plus which programs of a multiplex to publish.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ImportArgs {
	#[usage(flatten)]
	pub endpoint: Args,

	/// Import one program of a multi-program feed, by its PAT program number, or `all` to
	/// publish each program as its own broadcast (`event.hang` becomes `event/1.hang`,
	/// `event/2.hang`, ...). A multi-program feed requires this flag or `--passthrough`.
	#[usage(long)]
	pub program: Option<TsProgram>,

	/// Carry the entire MPEG-TS multiplex verbatim on one track.
	#[usage(long, conflicts = "--program", value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub passthrough: Option<bool>,
}

/// SRT export args: the endpoint, plus how a broadcast ending or being replaced is followed.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ExportArgs {
	#[usage(flatten)]
	pub endpoint: Args,

	/// How long to wait for the same publisher identity, or with `--stitch` a replacement, to
	/// come back once the broadcast ends (e.g. `10s`), then carry on with the same stream.
	/// Zero follows only an identity already serving. A replacement ends the stream unless
	/// `--stitch` is passed.
	#[usage(long, default = "0s")]
	pub follow: moq_tokio::cli::Duration,

	/// Follow another publisher identity that replaces the broadcast, as a full program switch
	/// on the same SRT connection.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub stitch: Option<bool>,

	/// Send the original multiplex from a passthrough track without remuxing.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub passthrough: Option<bool>,
}

impl ImportArgs {
	/// The library's selection for `--program`.
	pub fn program(&self) -> Option<moq_srt::Program> {
		self.program.map(|program| match program {
			TsProgram::One(program) => moq_srt::Program::One(program),
			TsProgram::All => moq_srt::Program::All,
		})
	}
}

/// The library config for `--latency`.
fn config(latency: Duration) -> moq_srt::Config {
	let mut config = moq_srt::Config::default();
	config.latency = latency;
	config
}

/// Point a multi-program refusal at the flag that resolves it.
// scan:allow(error-branch, edge): attach a CLI hint to the displayed SRT error
fn suggest_program(err: moq_srt::Error) -> anyhow::Error {
	let multiplex = matches!(
		err,
		moq_srt::Error::Mux(moq_mux::Error::Ts(
			moq_mux::container::ts::Error::MultiplePrograms { .. }
		))
	);
	let err = anyhow::Error::from(err);
	if multiplex {
		err.context(
			"choose one with `--program <n>`, publish each with `--program all`, or carry the whole feed with `--passthrough`",
		)
	} else {
		err
	}
}

/// Accept incoming SRT publishes into the Origin as `target.name`; reject requests (import).
pub async fn listen_import(target: ImportTarget, addr: SocketAddr, args: ImportArgs) -> anyhow::Result<()> {
	let ImportTarget { origin, name, ingest } = target;
	let program = args.program();
	let name = moq_net::Path::new(&name)?;
	let mut server = Server::bind(addr, config(args.endpoint.latency.into()))
		.await
		.with_context(|| format!("failed to bind SRT listener at {addr}"))?;
	tracing::info!(addr = %server.local_addr(), %name, "SRT listening (import)");
	notify_ready();

	// Each session finishes its tracks once the ingest stops, so they are joined before returning.
	let mut sessions = tokio::task::JoinSet::new();
	while let Some(Some(publish)) = crate::moq::until_stopped(&ingest.stop, server.accept_publish(&name)).await {
		// Reaped as it goes, so a long-lived listener holds only its live sessions.
		while let Some(result) = sessions.try_join_next() {
			if let Err(err) = result {
				tracing::error!(%name, %err, "SRT ingest task failed");
			}
		}
		let origin = origin.clone();
		let name = name.clone();
		let ingest = ingest.clone();
		let encryption = args.endpoint.encryption();
		sessions.spawn(async move {
			let mut import = Import::new(&origin, name.clone());
			import.ingest = ingest;
			import.encryption = encryption;
			import.mode = ImportMode::Semantic(program);
			if args.passthrough.unwrap_or_default() {
				import.mode = ImportMode::Passthrough;
			}
			if let Err(err) = publish.accept(import).await {
				let err = suggest_program(err);
				tracing::warn!(%name, err = format!("{err:#}"), "SRT ingest ended with error");
			}
		});
	}
	while let Some(result) = sessions.join_next().await {
		if let Err(err) = result {
			tracing::error!(%name, %err, "SRT ingest task failed");
		}
	}

	Ok(())
}

/// Serve SRT requests for `name` from the Origin; reject publishes (export).
pub async fn listen_export(
	origin: moq_net::origin::Consumer,
	addr: SocketAddr,
	name: String,
	args: ExportArgs,
) -> anyhow::Result<()> {
	let name = moq_net::Path::new(&name)?;
	let mut server = Server::bind(addr, config(args.endpoint.latency.into()))
		.await
		.with_context(|| format!("failed to bind SRT listener at {addr}"))?;
	let (follow, stitch) = (args.follow.into(), args.stitch.unwrap_or_default());
	tracing::info!(addr = %server.local_addr(), %name, "SRT listening (export)");
	notify_ready();

	while let Some(play) = server.accept_play(&name).await {
		let origin = origin.clone();
		let name = name.clone();
		let encryption = args.endpoint.encryption();
		tokio::spawn(async move {
			let mut export = Export::new(&origin, name.clone());
			export.follow = follow;
			export.stitch = stitch;
			export.encryption = encryption;
			export.passthrough = args.passthrough.unwrap_or_default();
			if let Err(err) = play.accept(export).await {
				tracing::warn!(%name, %err, "SRT request ended with error");
			}
		});
	}

	Ok(())
}

/// Dial a remote SRT server and pull its stream into the Origin under `target.name` (import).
pub async fn connect_import(target: ImportTarget, url: Url, args: ImportArgs) -> anyhow::Result<()> {
	let stop = target.ingest.stop.clone();
	let Some(parsed) = crate::moq::until_stopped(&stop, parse_url(&url)).await else {
		return Ok(());
	};
	let (addr, resource) = parsed?;
	let name = moq_net::Path::new(&target.name)?;
	tracing::info!(url = %RedactedUrl::new(&url), %name, "SRT client pulling");
	notify_ready();

	let client = moq_srt::Client::new(addr, resource, config(args.endpoint.latency.into())).map_err(suggest_program)?;
	let mut import = Import::new(&target.origin, name);
	import.ingest = target.ingest;
	import.mode = ImportMode::Semantic(args.program());
	if args.passthrough.unwrap_or_default() {
		import.mode = ImportMode::Passthrough;
	}
	import.encryption = args.endpoint.encryption();
	client.pull(import).await.map_err(suggest_program)
}

/// Push a broadcast from the Origin to a remote SRT server (export).
pub async fn connect_export(
	origin: moq_net::origin::Consumer,
	url: Url,
	name: String,
	args: ExportArgs,
) -> anyhow::Result<()> {
	let name = moq_net::Path::new(&name)?;
	let (addr, resource) = parse_url(&url).await?;
	tracing::info!(url = %RedactedUrl::new(&url), %name, "SRT client pushing");
	notify_ready();

	let client = moq_srt::Client::new(addr, resource, config(args.endpoint.latency.into()))?;
	let mut export = Export::new(&origin, name);
	export.follow = args.follow.into();
	export.stitch = args.stitch.unwrap_or_default();
	export.passthrough = args.passthrough.unwrap_or_default();
	export.encryption = args.endpoint.encryption();
	Ok(client.publish(export).await?)
}

/// Parse `srt://host:port?streamid=<resource>` into a resolved address and resource.
/// The resource falls back to the URL path when `streamid` is absent.
async fn parse_url(url: &Url) -> anyhow::Result<(SocketAddr, String)> {
	anyhow::ensure!(
		url.scheme() == "srt",
		"srt url must use the srt scheme: {}",
		RedactedUrl::new(url)
	);

	let host = url
		.host_str()
		.with_context(|| format!("srt url missing host: {}", RedactedUrl::new(url)))?;
	let port = url.port().context("srt url must include a port: srt://host:port")?;
	let addr = tokio::net::lookup_host((host, port))
		.await?
		.next()
		.with_context(|| format!("could not resolve {host}:{port}"))?;

	let resource = url
		.query_pairs()
		.find(|(key, _)| key == "streamid")
		.map(|(_, value)| value.into_owned())
		.unwrap_or_else(|| url.path().trim_matches('/').to_string());
	anyhow::ensure!(!resource.is_empty(), "srt url must include a streamid or path");

	Ok((addr, resource))
}

#[cfg(test)]
mod test;
