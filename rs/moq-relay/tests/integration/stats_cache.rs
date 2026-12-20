//! A relay's cache capacity holds with stats enabled while a subscriber rejoins often.

use std::time::Duration;

use bytes::Bytes;
use moq_net::frame::Frame;
use moq_relay::sim;

use crate::memory::{self, connect, newest};

/// The relay's cache target, a few seconds of the track.
const CAPACITY: u64 = 2 << 20;

/// Use six large frames per 1.98 s group to simulate 1.9 Mbit/s with few wakeups.
const FRAME: usize = 80_000;
const FRAME_MS: u64 = 330;
const GOP: u64 = 6;

/// How often the subscriber replaces its session, and how many times.
const REJOIN: Duration = Duration::from_secs(6);
const REJOINS: usize = WARMUP + 3;
/// Rejoins before the pool is expected to have reached its target.
const WARMUP: usize = 5;

/// The most the relay's pool held at any rejoin past the warmup, with a publisher on the
/// newest version and a subscriber on `version` that replaces its session every [`REJOIN`]:
/// it opens a new session and subscribes, then closes the old one.
async fn peak(version: moq_net::Version) -> u64 {
	let mut cache = moq_relay::cache::Config::default();
	cache.capacity = Some(CAPACITY.into());
	cache.headroom = Some(moq_relay::Size::NONE);
	let cache = cache.init().expect("cache");
	let pool = cache.pool.clone();
	let mut stats = moq_relay::stats::Config::default();
	stats.mode = Some(moq_relay::stats::Mode::Full);
	let cluster = memory::spawn_cluster(
		moq_relay::cluster::Options::default()
			.with_cache(cache)
			.with_stats(stats),
	);
	let auth = memory::public(&[""], &[], &[]);

	let origin = sim::origin();
	let broadcast = origin
		.route("cam", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let track = broadcast.broadcast().create_track("video", info).expect("create track");
	let _publisher = connect(
		moq_net::Client::new().with_publisher(origin.consume()),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("publisher connects");

	let writer = kio::clock::sim::spawn(async move {
		let payload = Bytes::from(vec![0u8; FRAME]);
		let mut group: Option<moq_net::group::Producer> = None;
		let mut frame = 0u64;
		loop {
			let timestamp = moq_net::Timestamp::from_millis(frame * FRAME_MS).expect("timestamp");
			let next = Frame::new(timestamp, payload.clone());
			match group.as_mut() {
				Some(group) if !frame.is_multiple_of(GOP) => group.write_frame(next).expect("write frame"),
				_ => {
					if let Some(done) = group.take() {
						done.finish().expect("finish group");
					}
					group = Some(track.append_group(next).expect("append group"));
				}
			}
			frame += 1;
			kio::clock::sleep(Duration::from_millis(FRAME_MS)).await;
		}
	});

	let mut previous = None;
	let mut peak = 0;
	for rejoin in 0..REJOINS {
		let subscriber = sim::origin();
		let session = connect(
			moq_net::Client::new().with_subscriber(subscriber.clone()),
			version,
			&cluster,
			&auth,
		)
		.await
		.expect("subscriber connects");
		let deadline = kio::clock::now().saturating_add(REJOIN);
		let (mut track, mut group) = kio::clock::timeout_at(deadline, async {
			let broadcast = subscriber
				.consume()
				.follow("cam", None)
				.expect("follow")
				.available()
				.await
				.expect("broadcast")
				.expect("broadcast available");
			let mut track = broadcast
				.track("video")
				.expect("track")
				.subscribe(None)
				.await
				.expect("subscribe");
			let mut group = track.recv_group().await.expect("receive group").expect("video group");
			group
				.read_frame()
				.await
				.expect("read frame")
				.expect("first video frame");
			(track, group)
		})
		.await
		.expect("replacement receives video before the next rejoin");
		drop(previous.replace(session));
		// Drain the first group and subsequent groups until the session closes.
		drop(kio::clock::sim::spawn(async move {
			loop {
				while let Ok(Some(_)) = group.read_frame().await {}
				let Ok(Some(next)) = track.recv_group().await else {
					break;
				};
				group = next;
			}
		}));
		kio::clock::sleep_until(deadline).await;
		if rejoin >= WARMUP {
			peak = peak.max(pool.used());
		}
	}
	writer.abort();
	peak
}

/// Stats session tagging never keeps the cache from paying down to its capacity while a
/// subscriber rejoins every few seconds ([moq-dev/moq#10330]), so its memory never grows at
/// the ingest rate. Exercises both lite-06 and lite-03 subscribers.
///
/// [moq-dev/moq#10330]: https://github.com/moq-dev/moq/issues/10330
#[kio::test]
async fn stats_keep_cache_capacity_under_rejoins() {
	// Two groups of slack: the pinned live edge, and what the next write's debt repays.
	let bound = CAPACITY + 2 * GOP * FRAME as u64;
	for alpn in ["moq-lite-06", "moq-lite-03"] {
		let peak = peak(alpn.parse().expect("version")).await;
		assert!(peak <= bound, "{alpn}: the pool held {peak} bytes, past {bound}");
	}
}
