#![cfg_attr(not(test), warn(clippy::panic))]

use moq_relay::{Config, Relay};

mod supervise;

#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static ALLOC: moq_tokio::jemalloc::Allocator = moq_tokio::jemalloc::Allocator;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	moq_tokio::crypto::install_default();

	// The whole startup sequence lives in `Relay::load` rather than here, so an
	// embedder gets it by calling one function instead of copying this file.
	// Extra routes and cloned handles go on the returned `Relay`; `run` keeps
	// the listeners and workers.
	let config = Config::load()?;
	if config.handoff.supervise {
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
