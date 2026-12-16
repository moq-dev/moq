//! Serve a known replay URL without registering it in the relay's route table.
//! Run with `cargo run -p moq-relay --example unlisted` and use the printed
//! URL with `watch.direct = true` and `watch.name = "replay/a"`.

use moq_net::{Path, Timescale, Timestamp, broadcast, frame::Frame, origin, track};
use moq_relay::{Config, Relay};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	rind_rustls::default_provider()
		.install_default()
		.expect("crypto provider");
	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse()?);
	config.listen.tls.generate = vec!["localhost".into()];
	config.web.ws = true;
	config.web.http.listen = Some("127.0.0.1:0".parse()?);
	config.auth.public_subscribe = vec!["camera/a".parse()?];

	let recording = broadcast::Info::new().produce();
	let info = track::Info::default()
		.with_timescale(Timescale::SECOND)
		.with_max_age(None);
	let catalog = recording.create_track("catalog.json", info).expect("fresh catalog");
	catalog
		.append_group(Frame::new(Timestamp::ZERO, b"{}".as_ref()))?
		.finish()?;

	let selection = origin::Unlisted::new(Path::from_static("camera/a"), &recording);
	let relay = Relay::load(config).await?;
	relay.cluster().on_unlisted(move |request| {
		if request.path().as_str() == "replay/a" {
			request.serve_unlisted(selection.clone());
		}
	});
	println!("ws://{}/", relay.web_addrs().http.expect("HTTP listener"));
	relay.run().await
}
