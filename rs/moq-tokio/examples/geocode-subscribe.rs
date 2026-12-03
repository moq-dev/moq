//! Discover and read a relay's geocode identity track over MoQ.
//!
//! With `demo/relay/localhost.toml` (or any relay with `[geocode]`), the relay
//! announces `geocode/node/<relay_id>` carrying track `identity.json`. This
//! example waits for that announce, SUBSCRIBEs the track, and prints the
//! UTF-8 JSON identity (`relay_id` is a JSON string; lat/lon and/or IATA).
//!
//! ```text
//! cargo run -p moq-tokio --example geocode-subscribe -- \
//!   --connect https://localhost:4443 --connect-tls-insecure
//! ```

use anyhow::Context;
use moq_net::*;

#[derive(usage_rs::Cli, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "geocode-subscribe")]
#[usage(settings)]
struct Config {
	/// MoQ client settings (`--connect`, TLS, versions, …).
	#[usage(flatten)]
	client: moq_tokio::connect::Config,

	/// QUIC settings.
	#[usage(flatten)]
	quic: moq_tokio::quic::Config,

	/// Announce prefix to watch (default `geocode`).
	#[usage(long, default = "geocode")]
	prefix: String,

	/// Track name inside each geocode broadcast (default `identity.json`).
	#[usage(long, default = "identity.json")]
	track: String,

	#[usage(flatten)]
	log: moq_tokio::Log,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let config = Config::parse();
	config.log.init()?;

	let url = config.client.url.clone().context("--connect is required")?;
	let client = config.client.init(config.quic)?;
	let origin = moq_tokio::origin::spawn();
	let reconnect = client.with_subscriber(origin.clone()).connect(url);

	let scope = Prefixes::from(Prefix::try_from(config.prefix.as_str()).context("invalid --prefix")?);
	let consumer = origin
		.scope("", &scope)
		.context("not allowed to consume geocode prefix")?
		.consume();
	let mut announced = consumer.announced();

	tracing::info!(prefix = %config.prefix, track = %config.track, "waiting for geocode announce");

	loop {
		tokio::select! {
			res = reconnect.closed() => return Ok(res?),
			Some(event) = announced.next() => match event {
				announce::Event::Present(update) => {
					tracing::info!(broadcast = %update.prefix, "geocode broadcast online");
					let broadcast = consumer.request(&update.prefix, None).await?;
					let mut track = broadcast.track(&config.track)?.subscribe(None).await?;
					while let Some(mut group) = track.recv_group().await? {
						while let Some(frame) = group.read_frame().await? {
							// Identity track is UTF-8 JSON (RFC 8259); reject UTF-7 / binary.
							let body = std::str::from_utf8(&frame.payload)
								.context("geocode identity frame is not UTF-8")?;
							let value: serde_json::Value =
								serde_json::from_str(body).context("geocode identity frame is not JSON")?;
							anyhow::ensure!(
								value.get("relay_id").is_some_and(|v| v.is_string()),
								"relay_id must be a JSON string"
							);
							println!("{body}");
						}
					}
					tracing::warn!(broadcast = %update.prefix, "geocode track ended");
				}
				announce::Event::Absent(update) => {
					tracing::warn!(broadcast = %update.prefix, "geocode broadcast gone");
				}
				_ => {}
			},
		}
	}
}
