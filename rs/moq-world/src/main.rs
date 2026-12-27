//! An interactive 3D world rendered on the CPU and streamed over MoQ.
//!
//! The reference producer for `demo/world`: it publishes one shared H.264 broadcast to a relay and
//! steers the camera with every viewer's `control` track. `demo/world/README.md` documents the
//! contract, which any world model can speak instead.
//!
//! - [`input`] follows the viewers and holds each one's latest control.
//! - [`world`] applies those controls to the camera and draws the frame.
//! - [`stream`] encodes and times each frame, and sleeps while nobody watches.

use std::num::NonZeroU16;

use anyhow::{Context, Result};

#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static ALLOC: moq_tokio::jemalloc::Allocator = moq_tokio::jemalloc::Allocator;

mod input;
mod scene;
mod stream;
mod world;

#[derive(usage_rs::Cli, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "moq-world")]
#[usage(completion, settings, unknown_env(prefix = "MOQ_"))]
struct Config {
	/// Path of the world's broadcast.
	#[usage(long, default = "world.hang")]
	broadcast: String,

	/// Path prefix the viewers publish their controls under ("{viewer-prefix}/{viewer}").
	#[usage(long, default = "viewer/world")]
	viewer_prefix: String,

	/// Frames rendered per second.
	#[usage(long, default = "25")]
	fps: NonZeroU16,

	/// Never draw the applied input sequence into the picture.
	#[usage(long)]
	no_marker: bool,

	/// The MoQ client configuration.
	#[usage(flatten)]
	client: moq_tokio::connect::Peer,

	/// QUIC transport tuning (`--quic-*`).
	#[usage(flatten)]
	quic: moq_tokio::quic::Config,

	/// The log configuration.
	#[usage(flatten)]
	log: moq_tokio::Log,
}

impl Config {
	/// Parse the process arguments, rendering failures through [`moq_tokio::cli::answer`]
	/// so a rejected `--connect` URL is never echoed.
	fn parse_args() -> Self {
		let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
		let argv: Vec<&std::ffi::OsStr> = args.iter().skip(1).map(std::ffi::OsString::as_os_str).collect();
		if let Some(reply) = Self::completion_request(args.get(1..).unwrap_or_default()) {
			print!("{reply}");
			std::process::exit(0);
		}
		Self::parse_from(&argv)
			.unwrap_or_else(|err| moq_tokio::cli::answer(Self::spec(), Self::command(), &argv, err).exit())
	}

	/// Refuse a config parsed from released spellings, naming what replaced each: they land on
	/// hidden fields that nothing honors.
	fn check_deprecated(&self) -> Result<()> {
		let mut deprecated = self.client.deprecated();
		deprecated.extend(self.quic.deprecated());
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		Ok(())
	}
}

async fn run(config: Config) -> Result<()> {
	let url = config.client.target.url.clone().context("--connect is required")?;
	let broadcast = moq_net::Path::new(&config.broadcast).context("invalid --broadcast")?;
	let viewer_prefix = moq_net::Path::new(&config.viewer_prefix).context("invalid --viewer-prefix")?;
	let client = config.client.init(config.quic)?;

	// Separate origins, so nothing received is published back.
	let publish_origin = moq_tokio::origin::spawn();
	let consume_origin = moq_tokio::origin::spawn();
	let viewers = consume_origin
		.consume()
		.scope(&viewer_prefix, &moq_net::Prefixes::all())
		.context("invalid viewer prefix")?;

	// Hidden until its tracks exist, so a viewer that discovers the world can play it.
	let route = publish_origin
		.route(&broadcast, moq_net::origin::RouteOptions::hidden())
		.context("failed to create the broadcast")?;
	let inputs = input::Inputs::default();
	let options = stream::Options {
		fps: config.fps,
		marker: !config.no_marker,
	};
	let stream = stream::Stream::new(route.broadcast().clone(), inputs.clone(), options).await?;
	route.announce().context("failed to announce the broadcast")?;

	tracing::info!(url = %moq_tokio::RedactedUrl::new(&url), %broadcast, viewers = %viewer_prefix, "connecting to relay");
	let connection = client
		.with_publisher(&publish_origin)
		.with_subscriber(consume_origin)
		.connect(url)
		.await
		.context("failed to connect")?;

	// Keep the result out of the `select!` arms, so the broadcast is always closed on shutdown.
	let result = tokio::select! {
		res = stream.run(connection.monitor()) => res,
		res = connection.closed() => res.map_err(Into::into),
		res = input::follow_viewers(&viewers, &inputs) => res,
	};
	route.broadcast().close();
	result
}

#[tokio::main]
async fn main() -> Result<()> {
	let config = Config::parse_args();
	config.log.init()?;
	config.check_deprecated()?;

	#[cfg(all(feature = "jemalloc", unix))]
	let jemalloc = moq_tokio::jemalloc::run();
	#[cfg(not(all(feature = "jemalloc", unix)))]
	let jemalloc = std::future::pending::<Result<()>>();

	tokio::select! {
		res = run(config) => res,
		Err(err) = jemalloc => Err(err).context("jemalloc profiler failed"),
		res = tokio::signal::ctrl_c() => res.context("failed to listen for ctrl-c"),
	}
}

#[cfg(test)]
mod test;
