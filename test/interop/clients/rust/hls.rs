//! HLS grid interop: `publish` writes a fixed frame schedule through moq-mux, whose catalog
//! measures and declares `sync.interval`, and `read` prints a broadcast's declared interval
//! and each rendition's groups, the first pts every HLS edge numbers segments from on that grid.
//! The harness reads this publisher and the native JS one (`js-native/hls.ts`), which publishes
//! the same schedule through `@moq/hang`, and requires the two readouts identical.
//!
//!     interop-hls publish URL BROADCAST
//!     interop-hls read URL BROADCAST
//!
//! Keep the schedule in step with `test/interop/clients/js-native/hls.ts`.
use std::time::Duration;

use anyhow::{Context, ensure};
use moq_mux::catalog::Stream;
use moq_mux::catalog::hang::Container;
use moq_mux::container::{Frame, Kind};
use tokio::io::AsyncBufReadExt;

/// One frame: its pts in milliseconds and whether it opens a group.
type Schedule = Vec<Vec<(u64, bool)>>;

/// Frames every `step` ms over `start..end`, opening a group every `gop` ms.
fn frames(start: u64, end: u64, step: u64, gop: u64) -> Vec<(u64, bool)> {
	(start..end)
		.step_by(step as usize)
		.map(|ms| (ms, (ms - start).is_multiple_of(gop)))
		.collect()
}

/// Video: 2s GOPs, a pause, then 3s GOPs off the grid. Audio: 100ms groups of 20ms frames, a
/// pause, then more. Each part ends in a discontinuity but the last, which the finish ends.
fn video() -> Schedule {
	vec![frames(0, 6000, 100, 2000), frames(20000, 30000, 100, 3000)]
}

fn audio() -> Schedule {
	vec![frames(0, 9000, 20, 100), frames(15000, 17000, 20, 100)]
}

fn write<R: Clone + Send + 'static>(
	mut producer: moq_mux::container::Producer<Container, R>,
	schedule: Schedule,
) -> anyhow::Result<moq_mux::container::Finished<Container, R>> {
	for (index, part) in schedule.into_iter().enumerate() {
		if index > 0 {
			producer.discontinuity()?;
		}
		for (ms, keyframe) in part {
			producer.write(Frame {
				decode: None,
				timestamp: moq_net::Timestamp::from_millis(ms)?,
				payload: bytes::Bytes::from_static(&[1]),
				keyframe,
				duration: None,
			})?;
		}
	}
	Ok(producer.finish()?)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let args: Vec<_> = std::env::args().collect();
	ensure!(
		args.len() == 4 && ["publish", "read"].contains(&args[1].as_str()),
		"usage: interop-hls publish|read URL BROADCAST"
	);
	let url: url::Url = args[2].parse()?;
	let path = &args[3];
	let mut config = moq_tokio::connect::Config::default();
	config.websocket.enabled = Some(false);
	// The reader takes each rendition's groups from history, which a moq-lite-05/06 copy never serves.
	config.version = vec!["moq-lite-07-wip".parse().map_err(anyhow::Error::msg)?];
	let client = config.init(Default::default())?.with_reconnect(false);
	let origin = moq_tokio::origin::spawn();

	if args[1] == "publish" {
		let route = origin.route(path, moq_net::origin::RouteOptions::hidden())?;
		let mut broadcast = route.broadcast().clone();
		let mut catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default())?;
		let track = broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.context("the track already exists")?;
		let config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		// Each producer owns its catalog entry, so both stay alive until the reader is done.
		let video_track = write(catalog.video(track, Container::legacy(Kind::Video), config)?, video())?;
		let track = broadcast
			.create_track("audio", catalog.track_info(hang::catalog::PRIORITY.audio))
			.context("the track already exists")?;
		let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let audio_track = write(catalog.audio(track, Container::legacy(Kind::Audio), config)?, audio())?;
		catalog.finish()?;

		let session = client
			.clone()
			.with_publisher(&origin)
			.connect(url)
			.established()
			.await?;
		route.announce()?;
		println!("hls ready");
		let mut commands = tokio::io::BufReader::new(tokio::io::stdin()).lines();
		ensure!(
			commands.next_line().await?.as_deref() == Some("clean end"),
			"reader did not acknowledge"
		);
		println!("hls acknowledged");
		drop((video_track, audio_track, catalog));
		session.close().await?;
		client.close().await;
		return Ok(());
	}

	let session = client
		.clone()
		.with_subscriber(origin.clone())
		.connect(url)
		.established()
		.await?;
	kio::clock::timeout(Duration::from_secs(30), async {
		let broadcast = origin
			.consume()
			.follow(path, None)?
			.available()
			.await?
			.context("went offline before serving")?;
		let mut catalogs =
			moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang).await?;
		// Both renditions, once the interval is declared.
		let catalog = loop {
			let catalog = catalogs
				.next()
				.await?
				.context("catalog ended before declaring its join interval")?
				.value;
			let renditions = catalog.video.renditions.len() + catalog.audio.renditions.len();
			if catalog.sync.interval.is_some() && renditions == 2 {
				break catalog;
			}
		};
		let interval = catalog.sync.interval.expect("checked above");
		println!("hls interval={}", interval.as_millis());
		let mut renditions: Vec<(&str, String, Container)> = Vec::new();
		for (name, config) in &catalog.video.renditions {
			renditions.push(("video", name.clone(), Container::try_from(config)?));
		}
		for (name, config) in &catalog.audio.renditions {
			renditions.push(("audio", name.clone(), Container::try_from(config)?));
		}
		for (kind, name, container) in renditions {
			use moq_mux::container::Container as _;
			let replay = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
			let mut groups = broadcast.track(&name)?.subscribe(replay).await?.ordered();
			let mut out = Vec::new();
			// A group given up on starts no segment.
			while let Some(mut group) = groups.next_group().await? {
				let Some(frame) = group.read_frame().await? else {
					continue;
				};
				let first = container.decode(frame)?.into_iter().next().context("an empty group")?;
				// A discontinuity marker has no payload and starts no segment.
				let mark = if first.payload.is_empty() { ":marker" } else { "" };
				// Group starts are left out: moq-mux keys groups by start while @moq/hang still
				// numbers them, and the schedule is what both must agree on.
				out.push(format!("{}{mark}", first.timestamp.as_millis()?));
			}
			ensure!(!out.is_empty(), "{kind} {name} published no groups");
			println!("hls {kind} {name} groups={}", out.join(","));
		}
		Ok::<_, anyhow::Error>(())
	})
	.await??;
	session.close().await?;
	client.close().await;
	Ok(())
}
