// cargo run -p hang --example subscribe

use std::time::Duration;

use moq_mux::catalog::Stream as _;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	// Optional: Use moq_tokio to configure a logger.
	moq_tokio::Log::new(tracing::Level::DEBUG).init()?;

	// Create an origin that the session can publish incoming broadcasts to.
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();

	// Run the subscription and the session in parallel.
	tokio::select! {
		res = run_session(origin) => res,
		res = run_subscribe(consumer) => res,
	}
}

// Connect to the server and subscribe to broadcasts.
// Automatically reconnects if the connection drops.
async fn run_session(origin: moq_net::origin::Producer) -> anyhow::Result<()> {
	// Optional: Use moq_tokio to make a QUIC client.
	let client = moq_tokio::connect::Config::default().init(Default::default())?;

	// For local development, use: http://localhost:4443/video-example.hang
	// The "anon" path is usually configured to bypass authentication; be careful!
	let url = url::Url::parse("https://cdn.moq.dev/anon/video-example.hang").unwrap();

	// Establish a connection with automatic reconnection.
	// with_subscriber() registers an OriginProducer for incoming data.
	// Use with_publisher() if you also want to publish from the session.
	let reconnect = client.with_subscriber(origin).connect(url).await?;

	// Wait until the reconnect loop stops (e.g. timeout exceeded).
	Ok(reconnect.closed().await?)
}

// List the announced broadcasts and play the first: follow it across publisher identities,
// playing afresh when another replaces it, until it goes offline.
async fn run_subscribe(consumer: moq_net::origin::Consumer) -> anyhow::Result<()> {
	let mut announced = consumer.announced();
	let mut playing: Option<tokio::task::JoinHandle<()>> = None;
	while let Some(event) = announced.next().await {
		match event {
			// The convention is that a publisher announces each broadcast's exact path.
			moq_net::announce::Event::Present(announce) => {
				tracing::info!(path = %announce.prefix, "broadcast announced");
				if let Some(old) = playing.take() {
					old.abort();
				}
				let consumer = consumer.clone();
				playing = Some(tokio::spawn(async move {
					if let Err(err) = follow(consumer, announce.prefix).await {
						tracing::warn!(%err, "playback failed");
					}
				}));
			}
			moq_net::announce::Event::Absent(announce) => {
				tracing::info!(path = %announce.prefix, "broadcast ended");
				if let Some(old) = playing.take() {
					old.abort();
				}
			}
			_ => {}
		}
	}
	anyhow::bail!("origin closed")
}

// Play each publisher identity serving `path`, starting afresh when another replaces it.
async fn follow(consumer: moq_net::origin::Consumer, path: moq_net::Path) -> anyhow::Result<()> {
	let mut following = consumer.follow(&path, None)?;
	let mut next = following.available().await?;
	while let Some(broadcast) = next {
		tracing::info!(%path, identity = ?broadcast.info().identity, "broadcast online");
		next = tokio::select! {
			played = play(broadcast) => {
				if let Err(err) = played {
					tracing::warn!(%err, "playback failed");
				}
				following.available().await?
			}
			changed = following.available() => changed?,
		};
	}
	Ok(())
}

// Read the catalog and media frames of one publisher identity.
async fn play(broadcast: moq_net::broadcast::Consumer) -> anyhow::Result<()> {
	// Read the catalog to discover available tracks.
	let mut catalog = moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang).await?;

	let info = catalog
		.next()
		.await?
		.ok_or_else(|| anyhow::anyhow!("no catalog"))?
		.value;

	// Find the first video track.
	let (name, config) = info
		.video
		.enabled()
		.next()
		.ok_or_else(|| anyhow::anyhow!("no video renditions"))?;

	tracing::info!(
		%name,
		codec = %config.codec,
		width = ?config.coded_width,
		height = ?config.coded_height,
		"subscribing to video track"
	);

	// Subscribe to the video track, joining the whole latency budget back and waiting as long for a
	// missing group.
	let latency = Duration::from_millis(500);
	let track_consumer = broadcast
		.track(hang::catalog::Reference::track(config, name))?
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(latency),
				},
			)
			.with_priority(1)]),
		)
		.await?;
	let mut ordered =
		moq_mux::container::Consumer::new(track_consumer, moq_mux::catalog::hang::Wire::try_from(config)?);

	// Read frames in latency-bounded presentation order.
	while let Some(read) = ordered.read().await? {
		match read {
			moq_mux::container::Read::Frame { frame, .. } => tracing::info!(
				timestamp = ?frame.timestamp,
				keyframe = frame.keyframe,
				bytes = frame.payload.len(),
				"received frame"
			),
			moq_mux::container::Read::Gap {
				timestamp, duration, ..
			} => {
				tracing::info!(?timestamp, ?duration, "media skipped")
			}
			moq_mux::container::Read::End { end, .. } => tracing::info!(?end, "media stopped"),
			other => tracing::info!(?other, "other read"),
		}
	}

	Ok(())
}

#[cfg(test)]
#[test]
fn plays_the_enabled_renditions_track() {
	use hang::catalog::{VideoCodec, VideoConfig};
	use moq_net::{Timestamp, frame::Frame};
	kio::clock::sim::run(async {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = hang::catalog::Catalog::<()>::default();
		let mut disabled = VideoConfig::new(VideoCodec::VP8);
		disabled.enabled = false;
		catalog.video.insert("disabled", disabled).unwrap();
		let mut enabled = VideoConfig::new(VideoCodec::VP8);
		enabled.track = Some("frames".into());
		catalog.video.insert("enabled", enabled).unwrap();

		let metadata = broadcast
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		metadata
			.append_group(Frame::new(Timestamp::ZERO, catalog.to_json().unwrap()))
			.unwrap()
			.finish_at(0)
			.unwrap();
		let _metadata = metadata.finish().unwrap();

		// Only the referenced track exists. Neither rendition name is a track.
		let frames = broadcast
			.create_track("frames", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut frames = moq_mux::container::Producer::new(
			frames,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
		);
		frames
			.write(moq_mux::container::Frame::new(Timestamp::from_secs(1).unwrap(), "picture").with_keyframe(true))
			.unwrap();
		let _frames = frames.finish().unwrap();
		play(broadcast.consume()).await.unwrap();
	});
}
