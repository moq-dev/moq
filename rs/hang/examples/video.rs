// cargo run --example video
use anyhow::Context;
use bytes::Bytes;
use moq_net::frame::Frame;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	// Optional: Use moq_tokio to configure a logger.
	moq_tokio::Log::new(tracing::Level::DEBUG).init()?;

	// Create an origin that we can publish to and the session can consume from.
	let origin = moq_tokio::origin::spawn();

	// Run the broadcast production and the session in parallel.
	// This is a simple example of how you can concurrently run multiple tasks.
	// tokio::spawn works too.
	tokio::select! {
		res = run_session(origin.clone()) => res,
		res = run_broadcast(origin) => res,
	}
}

// Connect to the server and publish our origin of broadcasts.
// Automatically reconnects if the connection drops.
async fn run_session(origin: moq_net::origin::Producer) -> anyhow::Result<()> {
	// Optional: Use moq_tokio to make a QUIC client.
	let client = moq_tokio::connect::Config::default().init(Default::default())?;

	// For local development, use: http://localhost:4443
	// The "anon" path is usually configured to bypass authentication; be careful!
	let url = url::Url::parse("https://cdn.moq.dev/anon/video-example").unwrap();

	// Establish a connection with automatic reconnection.
	// with_publisher() registers an OriginProducer. moq-net reads from its
	// consumer view internally. Pair with with_subscriber() if you also want
	// to subscribe to remote announcements.
	let reconnect = client.with_publisher(&origin).connect(url).await?;

	// Wait until the reconnect loop stops (e.g. timeout exceeded).
	Ok(reconnect.closed().await?)
}

// Create a video track with a catalog that describes it.
// The catalog can contain multiple tracks, used by the viewer to choose the best track.
// Returns the finished catalog, which must be held to keep serving it, and the video track.
fn create_track(
	broadcast: &mut moq_net::broadcast::Producer,
) -> anyhow::Result<(moq_net::track::Finished, moq_net::track::Producer)> {
	// Basic information about the video track.
	let video_track = "video";

	// Example video configuration
	// In a real application, you would get this from the encoder
	let mut video_config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		profile: 0x4D, // Main profile
		constraints: 0,
		level: 0x28,   // Level 4.0
		in_band: true, // SPS/PPS inline in bitstream (avc3)
	});
	video_config.coded_width = Some(1920);
	video_config.coded_height = Some(1080);
	video_config.bitrate = Some(5_000_000); // 5 Mbps
	video_config.framerate = Some(30.0);
	video_config.container = hang::catalog::Container::Legacy;

	// Create the catalog describing our video track.
	// Multiple renditions allow the viewer to choose based on their capabilities.
	let mut catalog = hang::catalog::Catalog::<()>::default();
	catalog.video.insert(video_track, video_config)?;

	// Publish the catalog as a "catalog.json" track in the broadcast.
	let catalog_track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.context("the track already exists")?;
	// This catalog never changes, so its one group starts at zero, where the media's timeline does.
	let group = catalog_track.append_group(Frame::new(moq_net::Timestamp::ZERO, catalog.to_json()?))?;
	group.finish_at(0)?;
	// It never changes either, so finish the track: readers know they have the whole catalog.
	let catalog_track = catalog_track.finish()?;

	// Actually create the media track now.
	// track_info() pins the microsecond timescale that the legacy container encodes with, and
	// declares the publisher priority so a subscriber orders this against a broadcast's audio.
	let track = broadcast
		.create_track(video_track, hang::container::track_info(hang::catalog::PRIORITY.video))
		.context("the track already exists")?;

	Ok((catalog_track, track))
}

// Produce a broadcast and publish it to the origin.
async fn run_broadcast(origin: moq_net::origin::Producer) -> anyhow::Result<()> {
	// Create a broadcast on the origin, hidden until its catalog and tracks exist.
	// NOTE: The path is empty because we're using the URL to scope the broadcast.
	let route = origin
		.route("", moq_net::origin::RouteOptions::hidden())
		.context("failed to create the route")?;
	let (_catalog, track) = create_track(&mut route.broadcast().clone())?;
	route.announce().context("failed to announce broadcast")?;

	// Wrap in a Producer for keyframe-based group management.
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	);

	// Not real frames of course. The first frame is a keyframe and starts the first group.
	let frame = moq_mux::container::Frame::new(
		moq_net::Timestamp::from_secs(1).unwrap(),
		Bytes::from_static(b"keyframe NAL data"),
	)
	.with_keyframe(true);
	producer.write(frame)?;

	kio::clock::sleep(tokio::time::Duration::from_secs(1)).await;

	let frame = moq_mux::container::Frame::new(
		moq_net::Timestamp::from_secs(2).unwrap(),
		Bytes::from_static(b"delta NAL data"),
	);
	producer.write(frame)?;

	kio::clock::sleep(tokio::time::Duration::from_secs(1)).await;

	// Marking this frame as a keyframe closes the current group and starts a new one.
	let frame = moq_mux::container::Frame::new(
		moq_net::Timestamp::from_secs(3).unwrap(),
		Bytes::from_static(b"keyframe NAL data"),
	)
	.with_keyframe(true);
	producer.write(frame)?;

	// The input ended: finish the track so readers see its end rather than an abort.
	let _finished = producer.finish()?;

	// Keep serving the finished broadcast for late readers, then drop the route to take it offline.
	kio::clock::sleep(tokio::time::Duration::from_secs(10)).await;

	Ok(())
}
