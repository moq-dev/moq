// cargo run -p hang --example video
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

	// For local development, use: http://localhost:4443/video-example.hang
	// The "anon" path is usually configured to bypass authentication; be careful!
	let url = url::Url::parse("https://cdn.moq.dev/anon/video-example.hang").unwrap();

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
// Returns the finished catalog, which must be held to keep serving it, and both media tracks.
fn create_tracks(
	broadcast: &moq_net::broadcast::Producer,
) -> anyhow::Result<(
	moq_net::track::Finished,
	moq_net::track::Producer,
	moq_net::track::Producer,
)> {
	// Basic information about the video track.
	let video_track = "video";

	// Example video configuration
	// In a real application, you would get this from the encoder
	let mut video_config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		profile: 0x42, // Constrained Baseline profile
		constraints: 0xC0,
		level: 0x0A,   // Level 1.0
		in_band: true, // SPS/PPS inline in bitstream (avc3)
	});
	video_config.coded_width = Some(16);
	video_config.coded_height = Some(16);
	video_config.framerate = Some(1.0);
	video_config.container = hang::catalog::Container::Legacy;

	// Create the catalog describing our video track.
	// Multiple renditions allow the viewer to choose based on their capabilities.
	let mut catalog = hang::catalog::Catalog::<()>::default();
	catalog.video.insert(video_track, video_config)?;
	catalog.audio.insert(
		"audio",
		hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
	)?;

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
	let audio = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.context("the track already exists")?;

	Ok((catalog_track, track, audio))
}

// Produce a broadcast and publish it to the origin.
async fn run_broadcast(origin: moq_net::origin::Producer) -> anyhow::Result<()> {
	// Create a broadcast on the origin, hidden until its catalog and tracks exist.
	// NOTE: The path is empty because we're using the URL to scope the broadcast.
	let route = origin
		.route("", moq_net::origin::RouteOptions::hidden())
		.context("failed to create the route")?;
	let (_catalog, track, audio) = create_tracks(route.broadcast())?;
	route.announce().context("failed to announce broadcast")?;

	// Wrap in a Producer for keyframe-based group management.
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
	);
	let mut audio = moq_mux::container::Producer::new(
		audio,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
	);
	// Send one video frame and 50 Opus packets per second on a shared timeline.
	let start = kio::clock::Instant::now();
	for second in 0..10 {
		let key = second % 2 == 0;
		let payload = if key { KEYFRAME } else { DELTA };
		producer.write(
			moq_mux::container::Frame::new(moq_net::Timestamp::from_secs(second)?, Bytes::from_static(payload))
				.with_keyframe(key)
				.with_duration(moq_net::Timestamp::from_secs(1)?),
		)?;

		// Every packet decodes independently. Only the first opens a new audio group.
		for packet in 0..50 {
			let at = moq_net::Timestamp::from_millis(second * 1000 + packet * 20)?;
			audio.write(
				moq_mux::container::Frame::new(at, Bytes::from_static(SILENCE))
					.with_keyframe(packet == 0)
					.with_duration(moq_net::Timestamp::from_millis(20)?),
			)?;
			let next = second * 1000 + (packet + 1) * 20;
			kio::clock::sleep_until(start.saturating_add(std::time::Duration::from_millis(next))).await;
		}
	}

	let _video = producer.finish()?;
	let _audio = audio.finish()?;
	// Keep serving both tracks and their catalog to late readers.
	kio::clock::sleep(std::time::Duration::from_secs(10)).await;
	Ok(())
}

// Two Annex B access units from libx264 at 16x16, 1 fps, ultrafast, with SEI removed.
// The IDR includes SPS and PPS. Its P-frame depends on it.
const KEYFRAME: &[u8] = &[
	0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x7b, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00,
	0x03, 0x00, 0x28, 0xf1, 0x22, 0x6a, 0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x0f, 0xc8, 0x00, 0x00, 0x01, 0x65, 0x88,
	0x84, 0x3a, 0x11, 0x8a, 0x00, 0x02, 0x18, 0xf1, 0xc0, 0x00, 0x40, 0xf6, 0x38, 0x00, 0x08, 0x79, 0x60,
];
const DELTA: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x20, 0x14, 0xa5];
// One 20 ms Opus packet of silence.
const SILENCE: &[u8] = &[0xf8, 0xff, 0xfe];

#[cfg(test)]
#[test]
fn reads_both_media_tracks() {
	use moq_mux::catalog::Stream as _;
	use moq_mux::container::{Consumer, Read};
	kio::clock::sim::run(async {
		let origin = moq_tokio::origin::spawn();
		let mut following = origin.consume().follow("", None).unwrap();
		let read = async {
			let broadcast = following.available().await.unwrap().unwrap();
			let mut catalog = moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang)
				.await
				.unwrap();
			let info = catalog.next().await.unwrap().unwrap().value;
			let (video, v) = info.video.enabled().next().unwrap();
			let (audio, a) = info.audio.enabled().next().unwrap();
			let mut video = Consumer::new(
				broadcast.track(video).unwrap().subscribe(None).await.unwrap(),
				moq_mux::catalog::hang::Wire::try_from(v).unwrap(),
			);
			let mut audio = Consumer::new(
				broadcast.track(audio).unwrap().subscribe(None).await.unwrap(),
				moq_mux::catalog::hang::Wire::try_from(a).unwrap(),
			);
			for (index, expected) in [SILENCE, KEYFRAME, DELTA].into_iter().enumerate() {
				let reader = if index == 0 { &mut audio } else { &mut video };
				let Some(Read::Frame { frame, .. }) = reader.read().await.unwrap() else {
					panic!("missing frame")
				};
				assert_eq!(frame.payload, expected);
			}
		};
		let (published, ()) = tokio::join!(run_broadcast(origin), read);
		published.unwrap();
	});
}
