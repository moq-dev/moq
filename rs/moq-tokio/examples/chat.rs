// cargo run -p moq-tokio --example chat

use anyhow::Context;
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
async fn run_session(origin: moq_net::origin::Producer) -> anyhow::Result<()> {
	// Optional: Use moq_tokio to make a QUIC client.
	let client = moq_tokio::connect::Config::default().init(Default::default())?;

	// For local development, use: http://localhost:4443
	// For a protected path, use client.with_credentials(tokens) instead of ?jwt= in the URL.
	let url = url::Url::parse("https://cdn.moq.dev/anon/chat-example").unwrap();

	// Establish a WebTransport/QUIC connection and MoQ handshake.
	// The connection automatically redials with backoff if it drops.
	let connection = client.with_publisher(&origin).connect(url).await?;

	// Wait until the connection gives up for good.
	connection.closed().await?;
	Ok(())
}

// Produce a broadcast and publish it to the origin.
async fn run_broadcast(origin: moq_net::origin::Producer) -> anyhow::Result<()> {
	// Create a route on the origin, which owns a new broadcast. A broadcast is a
	// collection of tracks, but in this example we'll only create one.
	// NOTE: The path is empty because we're using the URL to scope the broadcast.
	// If you put "alice" here, it would be published as "anon/chat-example/alice".
	// It starts hidden, so no viewer finds the broadcast before its track exists.
	// Dropping the route withdraws the broadcast, so keep it for as long as it should be live.
	let route = origin
		.route("", moq_net::origin::RouteOptions::hidden())
		.context("failed to create the route")?;

	// Create a track that we'll insert into the broadcast.
	// A track is a series of groups representing a live stream.
	// Frames are stamped with this host's wall clock in milliseconds, so the track declares that
	// timescale.
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = route
		.broadcast()
		.create_track("chat", info)
		.context("the track already exists")?;

	// The track exists, so let viewers find the broadcast.
	route.announce().context("failed to announce broadcast")?;

	// Create a group, which starts at its first frame's timestamp.
	// Each group is independent and the newest group(s) will be prioritized.
	let hello = now()?;
	// The group opens with its first frame.
	let mut group = track.append_group(Frame::new(hello, bytes::Bytes::from_static(b"Hello")))?;

	// Each frame is dependent on the previous frame, so older frames are prioritized.
	group.write_frame(Frame::new(hello, bytes::Bytes::from_static(b"World")))?;
	tracing::info!("wrote hello + world");

	// Sleep before sending our next message.
	kio::clock::sleep(tokio::time::Duration::from_secs(10)).await;

	// The next group starts where the previous one ends. Nothing follows this one, so it ends at its frame.
	let next = now()?;
	group.finish_at(next.value())?;
	let next_group = track.append_group(Frame::new(next, bytes::Bytes::from_static(b"foobarbaz")))?;
	next_group.finish_at(next.value())?;
	tracing::info!("wrote foobarbaz");

	// No more messages: finish the track so readers see its end rather than an abort.
	let _finished = track.finish()?;

	// Keep serving the finished track for late readers.
	kio::clock::sleep(tokio::time::Duration::from_secs(10)).await;

	// Take the broadcast offline. Dropping the route withdraws it too.
	route.broadcast().close();

	Ok(())
}

/// Milliseconds since the Unix epoch on this host's wall clock: the track's timescale.
fn now() -> anyhow::Result<moq_net::Timestamp> {
	let elapsed = kio::clock::wall().saturating_duration_since(kio::clock::Wall::UNIX_EPOCH);
	Ok(moq_net::Timestamp::from_millis(u64::try_from(elapsed.as_millis())?)?)
}

#[cfg(test)]
#[test]
fn live_reader_gets_both_groups() {
	kio::clock::sim::run(async {
		let origin = moq_tokio::origin::spawn();
		let mut following = origin.consume().follow("", None).unwrap();
		let read = async {
			let broadcast = following.available().await.unwrap().unwrap();
			let mut chat = broadcast.track("chat").unwrap().subscribe(None).await.unwrap();
			let mut first = chat.recv_group().await.unwrap().unwrap();
			assert_eq!(first.read_frame().await.unwrap().unwrap().payload, "Hello");
			assert_eq!(first.read_frame().await.unwrap().unwrap().payload, "World");
			assert!(first.read_frame().await.unwrap().is_none());
			let mut second = chat.recv_group().await.unwrap().unwrap();
			assert_eq!(second.read_frame().await.unwrap().unwrap().payload, "foobarbaz");
			assert!(second.read_frame().await.unwrap().is_none());
			assert!(chat.recv_group().await.unwrap().is_none());
		};
		let (result, ()) = tokio::join!(run_broadcast(origin), read);
		result.unwrap();
	});
}
