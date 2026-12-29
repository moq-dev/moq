#![cfg_attr(not(test), warn(clippy::panic))]

use anyhow::Context;
use moq_relay::{Config, Relay};

mod supervise;

#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static ALLOC: moq_tokio::jemalloc::Allocator = moq_tokio::jemalloc::Allocator;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	moq_tokio::crypto::install_default();
	if let Some(url) = healthcheck_arg(std::env::args_os().skip(1))? {
		return healthcheck(url).await;
	}

	// The whole startup sequence lives in `Relay::load` rather than here, so an
	// embedder gets it by calling one function instead of copying this file.
	// Extra routes and cloned handles go on the returned `Relay`; `run` keeps
	// the listeners and workers.
	let config = Config::load()?;
	if config.handoff.supervise.unwrap_or_default() {
		let code = supervise::supervise(&config.handoff).await?;
		std::process::exit(code);
	}
	// `Relay::load` accepts this for an embedder that decides admissions itself; nobody does here.
	anyhow::ensure!(
		!config.auth.is_empty(),
		"no auth source configured, so nobody could connect; set --auth-url to an auth server, or --auth-public to the path prefixes open to everyone (--auth-public '' opens every path, for local development)"
	);
	Relay::load(config).await?.run().await
}

/// Return the healthcheck URL when the standalone probe was requested. Keeping this before the
/// relay's normal argument parser lets the probe run from the scratch image without a config or
/// auth source.
fn healthcheck_arg(mut args: impl Iterator<Item = std::ffi::OsString>) -> anyhow::Result<Option<url::Url>> {
	let Some(arg) = args.next() else { return Ok(None) };
	let Some(raw) = arg.to_str() else { return Ok(None) };
	let value = if raw == "--healthcheck" {
		args.next().context("--healthcheck needs a URL")?
	} else if let Some(url) = raw.strip_prefix("--healthcheck=") {
		url.into()
	} else {
		return Ok(None);
	};
	anyhow::ensure!(args.next().is_none(), "--healthcheck accepts exactly one URL");
	let mut url = url::Url::parse(value.to_str().context("healthcheck URL is not UTF-8")?)?;
	anyhow::ensure!(
		matches!(url.scheme(), "http" | "https"),
		"healthcheck URL must use http or https"
	);
	if url.path().is_empty() || url.path() == "/" {
		url.set_path("/health");
	}
	Ok(Some(url))
}

/// Probe the relay's unauthenticated liveness route. A failed request is an unhealthy result,
/// which Docker reports as exit status 1 without requiring a shell in the image.
async fn healthcheck(url: url::Url) -> anyhow::Result<()> {
	use moq_net::loopback;
	// Leave a second for process startup within the documented 3s Docker deadline.
	// A local relay may serve a certificate for its public DNS name. Keep that
	// exception on this host, even if a proxy or a redirect points elsewhere.
	let client = reqwest::Client::builder()
		.timeout(std::time::Duration::from_secs(2))
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.resolve_to_addrs(loopback::NAME, &loopback::ADDRS)
		.danger_accept_invalid_certs(loopback::contains(&url))
		.build()?;
	let status = client.get(url).send().await?.status();
	anyhow::ensure!(status.is_success(), "healthcheck returned {status}");
	Ok(())
}
