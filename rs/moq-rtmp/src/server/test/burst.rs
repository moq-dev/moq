//! Exports of a source that hands over 2 s of media at once, as HLS segments do, over an RTMP
//! connection on a mocked clock.

use super::*;
use moq_mux::container::{Frame, export::Delay, fmp4};

/// Frames a second.
const RATE: u64 = 10;
/// How long each fragment runs, in seconds.
const SECONDS: u64 = 2;

/// Which end of the RTMP connection exports the broadcast.
#[derive(Clone, Copy, Debug)]
enum Direction {
	Play,
	Push,
}

const DIRECTIONS: [Direction; 2] = [Direction::Play, Direction::Push];

/// The byte that fills the slice of frame `index`.
fn mark(index: u64) -> u8 {
	u8::try_from(index).unwrap() + 1
}

/// Fragment `number`, one GOP whose slices carry a [`mark`] each.
fn fragment(muxer: &fmp4::Muxer, number: u64) -> bytes::Bytes {
	let time = |frame: u64| moq_net::Timestamp::from_micros(frame * 1_000_000 / RATE).unwrap();
	let start = number * SECONDS * RATE;
	let frames: Vec<_> = (start..start + SECONDS * RATE)
		.map(|index| {
			let kind = if index == start { IDR[0] } else { 0x41 };
			Frame::new(time(index), vec![0, 0, 0, 4, kind, 0x88, mark(index), 0x80])
				.with_keyframe(index == start)
				.with_duration(Some(time(1)))
		})
		.collect();
	muxer.fragment(number as u32, &frames, None).unwrap()
}

/// Import `count` fMP4 fragments, each handed over as its last frame ends, and export them `delay`
/// behind as they come. Returns how the export ended, the marks the peer received, and how long it
/// took.
async fn run(direction: Direction, count: u64, delay: Delay) -> (Result<()>, Vec<u8>, Duration) {
	let origin = moq_tokio::origin::spawn();
	let route = origin.route(cam0(), Default::default()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut importer = fmp4::Import::new(broadcast, catalog.reserve());
	route.announce().unwrap();

	let mut config = VideoConfig::new(hang::catalog::H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: false,
	});
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(RATE as f64);
	config.description = Some(avcc(0x1f).into());
	let muxer = fmp4::Muxer::video(&config).unwrap();
	let feed = async {
		importer.decode(&muxer.init().unwrap().unwrap()).unwrap();
		for number in 0..count {
			kio::clock::sleep(Duration::from_secs(SECONDS)).await;
			importer.decode(&fragment(&muxer, number)).unwrap();
		}
		let _finished = importer.finish().unwrap();
		catalog.finish().unwrap();
		// Served until the export is through with it.
		std::future::pending::<()>().await
	};

	let consumer = origin.consume();
	let (client, server) = pipe();
	let session = async {
		match direction {
			Direction::Play => {
				let mut export = Export::new(&consumer, cam0());
				export.delay = delay;
				let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
				let (result, _) = tokio::join!(
					async { play_request(server).await.accept(export).await },
					play_video(client, client::Config::default(), tx),
				);
				let mut received = Vec::new();
				while let Some(body) = rx.recv().await {
					received.push(body);
				}
				(result, received)
			}
			Direction::Push => {
				let broadcast = available(&consumer).await;
				let mut push = crate::Push::new("cam0", moq_mux::Source::new(consumer.clone(), broadcast));
				push.delay = delay;
				let client = crate::Client::with_stream(client, &"rtmp://localhost/live".parse().unwrap())
					.await
					.unwrap();
				tokio::join!(client.publish(push), async {
					let mut published = publish_request(server).await.open().await.unwrap();
					let mut received = Vec::new();
					while let Some(message) = published.next().await.unwrap() {
						received.push(message.data);
					}
					received
				})
			}
		}
	};
	let start = kio::clock::Instant::now();
	let (result, received) = tokio::select! {
		ended = kio::clock::timeout(Duration::from_secs(300), session) => ended.expect("the export never ended"),
		() = feed => unreachable!("the feed waits for the export"),
	};
	// Past the sequence header, each body is a tag header, a NAL length, and the slice.
	let marks = received
		.iter()
		.filter(|body| body[1] == 1)
		.map(|body| body[11])
		.collect();
	(result, marks, start.elapsed())
}

/// With no delay given, the export waits as long as the source declares, and sends all of it.
#[tokio::test(start_paused = true)]
async fn a_bursty_source_exports_whole_by_default() {
	for direction in DIRECTIONS {
		let (result, marks, _) = run(direction, 6, Delay::Auto).await;
		result.unwrap();
		let expected: Vec<_> = (0..6 * SECONDS * RATE).map(mark).collect();
		assert_eq!(marks, expected, "{direction:?}");
	}
}

/// A delay the source's bursts outrun fails the export and names the delay, long before the source
/// ends, rather than run on with no video.
#[tokio::test(start_paused = true)]
async fn a_delay_shorter_than_the_burst_fails() {
	let delay = Duration::from_millis(500);
	for direction in DIRECTIONS {
		let (result, marks, took) = run(direction, 12, Delay::Fixed(delay)).await;
		match result {
			Err(crate::Error::Mux(moq_mux::Error::EmptyTrack { delay: reported, .. })) => {
				assert_eq!(reported, delay, "{direction:?}")
			}
			other => panic!("{direction:?}: {other:?}"),
		}
		assert!(marks.is_empty(), "{direction:?}: {marks:?}");
		assert!(took < Duration::from_secs(12 * SECONDS), "{direction:?}: took {took:?}");
	}
}
