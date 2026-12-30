//! RTMP endpoints. Listeners are directional: an import listener accepts
//! publishes only (rejecting plays), an export listener serves plays only
//! (rejecting publishes). The operator declares direction; the peer can't choose.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use moq_mux::container::export::Delay;
use moq_rtmp::{Client, Connect, Export, Import, Pull, Push, Request, Server};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::moq::{ImportTarget, notify_ready};

/// RTMP endpoint args: exactly one of `--connect` (dial) / `--listen` (bind).
/// The parent direction fixes whether that dial/bind pushes or pulls. Import uses
/// this directly; export wraps it in [`ExportArgs`] for the egress-only knobs.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(group("rtmp-mode", required))]
pub struct Args {
	/// Dial `rtmp://host[:1935]/<app>/<key>` or `rtmps://host[:443]/<app>/<key>`,
	/// trusting the system's root certificates for RTMPS.
	#[usage(name = "rtmp-connect", long = "connect", value_name = "URL", group = "rtmp-mode")]
	pub connect: Option<Url>,

	/// Bind an RTMP listener, bridging the single `--broadcast` (the RTMP app/key
	/// is accepted but not used for routing).
	#[usage(name = "rtmp-listen", long = "listen", value_name = "ADDR", group = "rtmp-mode")]
	pub listen: Option<SocketAddr>,
}

/// RTMP export args: the endpoint plus egress-only tuning. Split from the import
/// side so the frame-drop knob only shows where it applies.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct ExportArgs {
	#[usage(flatten)]
	pub endpoint: Args,

	/// How far behind the source each frame is released (e.g. `2s`), and how late a stalled
	/// group may fall before it is skipped. Late video resumes at its next keyframe; zero
	/// releases available frames without deadline drops.
	/// Omit it to wait as long as the source needs: 500ms past the largest `delay` and `jitter`
	/// its catalog declares, so a source sent in bursts, such as HLS segments, goes out whole.
	#[usage(long)]
	pub delay: Option<moq_tokio::cli::Duration>,

	/// The released spelling of `--delay`.
	#[usage(long = "max-age", hide = true)]
	max_age: Option<moq_tokio::cli::Duration>,

	/// The released spelling of `--delay`, before `--max-age`.
	#[usage(long = "latency-max", hide = true)]
	latency_max: Option<moq_tokio::cli::Duration>,
}

impl ExportArgs {
	pub(crate) fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.max_age.is_some() {
			found.flag("--max-age", None, "--delay");
		}
		if self.latency_max.is_some() {
			found.flag("--latency-max", None, "--delay");
		}
		found
	}
}

/// Accept incoming RTMP publishes into the Origin as `target.name`; reject plays (import).
pub async fn listen_import(target: ImportTarget, addr: SocketAddr) -> anyhow::Result<()> {
	let ImportTarget { origin, name, ingest } = target;
	let name = moq_net::Path::new(&name)?;
	let mut server = Server::bind(addr, Default::default())
		.await
		.with_context(|| format!("failed to bind RTMP listener at {addr}"))?;
	tracing::info!(%addr, %name, "RTMP listening (import)");
	notify_ready();

	// Each session finishes its tracks once the ingest stops, so they are joined before returning.
	let mut sessions = tokio::task::JoinSet::new();
	while let Some(request) = crate::moq::until_stopped(&ingest.stop, server.accept()).await {
		// Reaped as it goes, so a long-lived listener holds only its live sessions.
		while let Some(result) = sessions.try_join_next() {
			if let Err(err) = result {
				tracing::error!(%name, %err, "RTMP ingest task failed");
			}
		}
		match request {
			Request::Publish(publish) => {
				let origin = origin.clone();
				let name = name.clone();
				let ingest = ingest.clone();
				sessions.spawn(async move {
					let mut import = Import::new(&origin, name.clone());
					import.ingest = ingest;
					if let Err(err) = publish.accept(import).await {
						tracing::warn!(%name, %err, "RTMP ingest ended with error");
					}
				});
			}
			Request::Play(play) => {
				tokio::spawn(async move {
					let _ = play.reject("this is an import listener; it does not serve plays").await;
				});
			}
			_ => {}
		}
	}
	while let Some(result) = sessions.join_next().await {
		if let Err(err) = result {
			tracing::error!(%name, %err, "RTMP ingest task failed");
		}
	}
	Ok(())
}

/// Serve RTMP plays of `name` from the Origin; reject publishes (export).
pub async fn listen_export(
	origin: moq_net::origin::Consumer,
	addr: SocketAddr,
	name: String,
	delay: Option<Duration>,
) -> anyhow::Result<()> {
	let name = moq_net::Path::new(&name)?;
	let mut server = Server::bind(addr, Default::default())
		.await
		.with_context(|| format!("failed to bind RTMP listener at {addr}"))?;
	tracing::info!(%addr, %name, "RTMP listening (export)");
	notify_ready();

	loop {
		match server.accept().await {
			Request::Play(play) => {
				let origin = origin.clone();
				let name = name.clone();
				tokio::spawn(async move {
					let mut export = Export::new(&origin, name.clone());
					export.delay = delay.map_or(Delay::Auto, Delay::Fixed);
					if let Err(err) = play.accept(export).await {
						tracing::warn!(%name, %err, "RTMP play ended with error");
					}
				});
			}
			Request::Publish(publish) => {
				tokio::spawn(async move {
					let _ = publish
						.reject("this is an export listener; it does not accept publishes")
						.await;
				});
			}
			_ => {}
		}
	}
}

/// Dial a remote RTMP server and pull its play into the Origin under `target.name` (import).
pub async fn connect_import(target: ImportTarget, url: Url) -> anyhow::Result<()> {
	let stop = target.ingest.stop.clone();
	let (connect, key) = parse_url(&url)?;
	let name = moq_net::Path::new(&target.name)?;
	// The stream key is the ingest credential, so log the URL without it instead.
	tracing::info!(url = %connect.url, %name, "RTMP client pulling");
	notify_ready();

	let Some(client) = crate::moq::until_stopped(&stop, Client::connect(connect)).await else {
		return Ok(());
	};
	let client = client?;
	let mut pull = Pull::new(&key, &target.origin, name);
	pull.ingest = target.ingest;
	Ok(client.pull(pull).await?)
}

/// Push a broadcast from the Origin to a remote RTMP server (export), once it is served,
/// unless `stop` is cancelled first.
pub async fn connect_export(
	origin: moq_net::origin::Consumer,
	url: Url,
	name: String,
	delay: Option<Duration>,
	stop: CancellationToken,
) -> anyhow::Result<()> {
	let name = moq_net::Path::new(&name)?;
	let (connect, key) = parse_url(&url)?;
	// Wait for the broadcast to be served before dialing; the FLV export resolves any
	// referenced sibling broadcast through the same origin.
	let format = moq_mux::catalog::CatalogFormat::default();
	let Some((source, _)) = crate::follow::serving(&origin, name.clone(), format, stop.cancelled_owned()).await? else {
		return Ok(());
	};

	// The stream key is the ingest credential, so log the URL without it instead.
	tracing::info!(url = %connect.url, %name, "RTMP client pushing");
	notify_ready();

	let client = Client::connect(connect).await?;
	let mut push = Push::new(&key, source);
	push.delay = delay.map_or(Delay::Auto, Delay::Fixed);
	Ok(client.publish(push).await?)
}

/// Split `rtmp[s]://host[:port]/<app>/<key>` into what to dial and the stream key.
/// `rtmps://` trusts the system's root certificates.
fn parse_url(url: &Url) -> anyhow::Result<(Connect, String)> {
	anyhow::ensure!(
		matches!(url.scheme(), "rtmp" | "rtmps"),
		"rtmp url must use rtmp:// or rtmps://: {}",
		url.scheme()
	);
	// Refused before anything logs the URL, since these could carry secrets.
	anyhow::ensure!(
		url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(),
		"rtmp url must not carry credentials, a query, or a fragment"
	);
	let path = url.path().trim_matches('/').to_string();
	let (app, key) = path.split_once('/').unwrap_or((&path, ""));
	anyhow::ensure!(
		!app.is_empty() && !key.is_empty(),
		"rtmp url must include an app and stream key: rtmp://host/<app>/<key>"
	);
	let mut dial = url.clone();
	dial.set_path(app);
	let mut connect = Connect::new(dial);
	if url.scheme() == "rtmps" {
		connect = connect.with_tls(std::sync::Arc::new(moq_tokio::tls::Connect::default().build()?));
	}
	Ok((connect, key.to_string()))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse(url: &str) -> anyhow::Result<(Connect, String)> {
		parse_url(&Url::parse(url).unwrap())
	}

	#[test]
	fn splits_the_key_from_the_dial_url() {
		let (connect, key) = parse("rtmp://127.0.0.1:1936/live/cam0").unwrap();
		assert_eq!(connect.url.as_str(), "rtmp://127.0.0.1:1936/live");
		assert_eq!(key, "cam0");
	}

	#[test]
	fn requires_app_and_key() {
		assert!(parse("rtmp://127.0.0.1/live").is_err());
		assert!(parse("rtmp://127.0.0.1/").is_err());
	}

	#[test]
	fn refuses_secrets_outside_the_key() {
		assert!(parse("rtmps://u:p@127.0.0.1/live/cam0").is_err());
		assert!(parse("rtmps://127.0.0.1/live/cam0?token=x").is_err());
	}

	#[test]
	fn refuses_other_schemes() {
		assert!(parse("http://127.0.0.1/live/cam0").is_err());
	}
}
