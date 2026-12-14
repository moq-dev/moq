//! What the relay that origin-serves a broadcast keeps past cache pressure: the groups an
//! in-process consumer pins, and the floor of every track it originates.

use std::time::Duration;

use bytes::Bytes;
use moq_net::frame::Frame;
use moq_net::track::{Range, Start, Subscription};
use moq_relay::sim;

use crate::memory::{self, connect, newest};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A publisher's origin whose own cache keeps only each track's newest group, so the relay
/// cannot fetch back what its cache let go.
fn forgetful_origin() -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::default();
	config.pool = moq_net::cache::Pool::new(
		moq_net::cache::Config::default()
			.with_capacity(0)
			.with_expiry(moq_net::cache::DEFAULT_EXPIRY),
	);
	let (origin, driver) = moq_net::origin::Producer::new(config);
	drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
	origin
}

/// Under pressure that evicts everything evictable, the groups a consumer in the relay pinned
/// and the floor behind the live edge stay cached, and a subscriber asking for them from
/// the relay receives them.
#[kio::test]
async fn pins_and_the_floor_serve_a_subscriber_after_pressure() {
	let mut cache = moq_relay::cache::Config::default();
	// Bounded, so a shrink reaches every track, and with no governor, so the test shrinks it.
	cache.capacity = Some((1u64 << 40).into());
	cache.headroom = Some(moq_relay::Size::NONE);
	let cache = cache.init().expect("cache");
	let pool = cache.pool.clone();
	let cluster = memory::spawn_cluster(moq_relay::cluster::Options::default().with_cache(cache));
	let auth = memory::public(&[""], &[], &[]);

	let origin = forgetful_origin();
	let broadcast = origin
		.route("cam", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	// History a viewer may reach: an authored track's default max age serves only the edge,
	// and the retention it clamps would leave the floor nothing to keep.
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let track = broadcast.broadcast().create_track("video", info).expect("create track");
	let _publisher = connect(
		moq_net::Client::new().with_publisher(origin.consume()),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("publisher connects");

	// A segmenter inside the relay, reading the track from the relay's own origin.
	let relayed = kio::clock::timeout(
		TIMEOUT,
		cluster.origin.consume().follow("cam", None).unwrap().available(),
	)
	.await
	.expect("the broadcast reaches the relay")
	.expect("routable")
	.expect("a broadcast");
	let segmenter = relayed.track("video").expect("track handle");
	let mut reading = kio::clock::timeout(TIMEOUT, segmenter.subscribe(None))
		.await
		.expect("subscribing hung")
		.expect("subscribe");

	// A group a second, each one frame; the segmenter pins a segment of three once it has it.
	let mut pin = None;
	for second in 0..12u64 {
		let start = moq_net::Timestamp::from_millis(second * 1000).expect("timestamp");
		track
			.append_group(Frame::new(start, Bytes::from(vec![second as u8; 4_000])))
			.expect("append group")
			.finish()
			.expect("finish group");
		let group = kio::clock::timeout(TIMEOUT, reading.recv_group())
			.await
			.expect("the group reaches the relay")
			.expect("recv group")
			.expect("track open");
		assert_eq!(group.start, second * 1000);
		if second == 4 {
			pin = Some(
				segmenter
					.pin(2000..5000)
					.expect("the default pin budget fits a segment"),
			);
		}
		kio::clock::sleep(Duration::from_secs(1)).await;
	}

	// Pressure: a target of nothing evicts all that is evictable.
	pool.resize(0);
	// The pin keeps 2-4; the floor keeps the five seconds behind the live edge at 11.
	// The live edge stays too, though not counted as pinned: the relay's lite-07 copy reflies,
	// so its content is evictable by tier, and its one frame is within the warm head Tier 3
	// keeps. Billing it as pinned is https://github.com/moq-dev/moq/issues/11122.
	assert!(
		pool.used() <= pool.pinned() + 4_000 + (1 << 10) * 8,
		"everything else went"
	);

	// A viewer asking the relay for the pinned segment and the floor receives them and the
	// edge, each whole.
	let viewer = sim::origin();
	let _session = connect(
		moq_net::Client::new().with_subscriber(viewer.clone()),
		newest(),
		&cluster,
		&auth,
	)
	.await
	.expect("viewer connects");
	let remote = kio::clock::timeout(TIMEOUT, viewer.consume().follow("cam", None).unwrap().available())
		.await
		.expect("the broadcast reaches the viewer")
		.expect("routable")
		.expect("a broadcast");
	// The segment and the floor onward, as two ranges: the group between them is gone, and
	// one range reaching across it would wait on the upstream that no longer holds it either.
	let mut segment = Range::from(Start::Time(2000));
	segment.end = Some(4000);
	// With no staleness bound, since these are history by design.
	let subscription = Subscription::default().with_ranges([segment, Range::from(Start::Time(6000))]);
	let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track("video").expect("track").subscribe(subscription))
		.await
		.expect("subscribing hung")
		.expect("subscribe");
	// Newest first, as history is delivered.
	let mut received = Vec::new();
	for _ in 0..9 {
		let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.unwrap_or_else(|_| panic!("a group arrives after {received:?}"))
			.expect("recv group")
			.expect("track open");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("a frame arrives")
			.expect("read frame")
			.expect("the group holds its frame");
		assert_eq!(frame.payload.len(), 4_000);
		received.push(group.start);
	}
	received.sort_unstable();
	assert_eq!(received, vec![2000, 3000, 4000, 6000, 7000, 8000, 9000, 10000, 11000]);
	drop(pin);
}
