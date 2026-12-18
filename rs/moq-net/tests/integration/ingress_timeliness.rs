#![cfg(feature = "async")]

//! A relay's ingress timeliness follows the publisher's feed, not its viewers: a viewer
//! leaving and coming back, or pausing one track while another stays subscribed, counts no
//! stall, and a viewer reaching back into history puts no fill into `drift`.

use crate::WithMax as _;
use crate::support;

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::track::{Info, Range, Subscription};
use moq_net::{Timestamp, Version, broadcast, origin, stats, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

/// The wires a relay's copy of a timed track keeps its timescale on. A lite-06 copy holds
/// unscaled timestamps, which sample nothing.
const VERSIONS: &[&str] = &[
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-20",
	"moq-transport-22",
	"moq-transport-23",
];

/// How often the publisher starts a group.
const PACE: Duration = Duration::from_millis(100);

/// The frames of each group, sent evenly across its [`PACE`], so a wire that stamped every
/// frame with its group's start would read the later ones late.
const FRAMES: u32 = 4;

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// A publisher, a relay it publishes to that meters its ingress in `registry`, and a viewer
/// subscribing through the relay.
struct Chain {
	viewer: origin::Producer,
	video: track::Producer,
	_catalog: track::Producer,
	_hold: (origin::Producer, origin::Producer, origin::Route, MockPair, MockPair),
}

impl Chain {
	async fn new(version: Version, registry: &stats::Registry) -> Self {
		let publisher = produce_origin(1);
		let relay = produce_origin(2);
		let viewer = produce_origin(3);

		let mut options = MockConnectOptions::new(version);
		options.client_publish = Some(publisher.consume());
		options.server_subscribe = Some(relay.clone());
		options.server_stats = registry
			.tier(stats::Tier::default())
			.session(stats::SessionInfo::new(moq_net::Path::from_static("root")));
		let ingest = connect_mock(options).await;

		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(relay.consume());
		options.client_subscribe = Some(viewer.clone());
		let egress = connect_mock(options).await;

		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let video = route
			.broadcast()
			.create_track(
				"video",
				Info::default()
					.with_timescale(moq_net::Timescale::MILLI)
					.with_max_age(None),
			)
			.unwrap();
		// Untimed, as a catalog is: it ingests but never samples the timeline.
		let catalog = route
			.broadcast()
			.create_track("catalog.json", Info::default().with_max_age(None))
			.unwrap();
		let snapshot = catalog
			.append_group(Frame::new(Timestamp::unscaled(0), &b"catalog"[..]))
			.unwrap();
		snapshot.finish().unwrap();
		route.announce().unwrap();

		Self {
			viewer,
			video,
			_catalog: catalog,
			_hold: (publisher, relay, route, ingest, egress),
		}
	}

	/// The viewer's view of the broadcast through the relay.
	async fn remote(&self) -> broadcast::Consumer {
		let consumer = self.viewer.consume();
		kio::clock::timeout(TIMEOUT, consumer.follow("live", None).unwrap().available())
			.await
			.unwrap()
			.unwrap()
			.unwrap()
	}

	/// Publish a group of video every [`PACE`] for `duration`, from media time `from`, each
	/// frame as it is due.
	async fn publish(&self, from: Duration, duration: Duration) -> Duration {
		let stamp = |at: Duration| Timestamp::from_millis(at.as_millis() as u64).unwrap();
		let mut at = from;
		let end = from + duration;
		while at < end {
			let mut group = self.video.append_group(Frame::new(stamp(at), &b"frame"[..])).unwrap();
			for _ in 1..FRAMES {
				kio::clock::sleep(PACE / FRAMES).await;
				at += PACE / FRAMES;
				group.write_frame(Frame::new(stamp(at), &b"frame"[..])).unwrap();
			}
			group.finish().unwrap();
			kio::clock::sleep(PACE / FRAMES).await;
			at += PACE / FRAMES;
		}
		at
	}
}

/// The relay's ingress traffic.
fn ingress(registry: &stats::Registry) -> stats::Traffic {
	registry
		.snapshot()
		.traffic()
		.into_iter()
		.filter(|(_, role, _)| *role == stats::Role::Subscriber)
		.fold(stats::Traffic::default(), |mut sum, (_, _, traffic)| {
			sum.add(traffic);
			sum
		})
}

/// Read groups from `subscriber` until one at or past `until` arrives.
async fn read_until(subscriber: &mut track::Subscriber, until: u64) {
	loop {
		let group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.expect("a group arrives")
			.unwrap()
			.expect("the track is live");
		if group.start >= until {
			return;
		}
	}
}

/// A viewer that leaves and comes back while the publisher keeps sending, within the relay's
/// cache expiry or long after it, counts no stall: the gap is the relay's, not the publisher's.
#[kio::test]
async fn a_viewer_leaving_and_returning_counts_no_stall() {
	for gap in [Duration::from_secs(2), Duration::from_secs(60)] {
		for &version in VERSIONS {
			let version: Version = version.parse().unwrap();
			let registry = stats::Registry::new(Default::default());
			let chain = Chain::new(version, &registry).await;
			let remote = chain.remote().await;

			let mut video = remote.track("video").unwrap().subscribe(None).await.unwrap();
			let (at, ()) = futures::join!(
				chain.publish(Duration::ZERO, Duration::from_secs(2)),
				read_until(&mut video, 1)
			);
			drop(video);
			let at = chain.publish(at, gap).await;

			let mut video = remote.track("video").unwrap().subscribe(None).await.unwrap();
			futures::join!(chain.publish(at, Duration::from_secs(2)), read_until(&mut video, 1));

			let traffic = ingress(&registry);
			assert!(
				traffic.drift.total() > 0,
				"{version} after {gap:?}: the relay sampled the feed"
			);
			assert_eq!(
				traffic.stalls, 0,
				"{version} after {gap:?}: the publisher never stopped"
			);
		}
	}
}

/// A viewer pausing video while it keeps the catalog subscribed counts no stall on resume.
#[kio::test]
async fn a_paused_track_beside_a_subscribed_catalog_counts_no_stall() {
	for &version in VERSIONS {
		let version: Version = version.parse().unwrap();
		let registry = stats::Registry::new(Default::default());
		let chain = Chain::new(version, &registry).await;
		let remote = chain.remote().await;

		let mut catalog = remote.track("catalog.json").unwrap().subscribe(None).await.unwrap();
		kio::clock::timeout(TIMEOUT, catalog.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let mut video = remote.track("video").unwrap().subscribe(None).await.unwrap();
		let (at, ()) = futures::join!(
			chain.publish(Duration::ZERO, Duration::from_secs(2)),
			read_until(&mut video, 1)
		);
		drop(video);
		let at = chain.publish(at, Duration::from_secs(30)).await;

		let mut video = remote.track("video").unwrap().subscribe(None).await.unwrap();
		futures::join!(chain.publish(at, Duration::from_secs(2)), read_until(&mut video, 1));

		assert_eq!(ingress(&registry).stalls, 0, "{version}: the publisher never stopped");
		drop(catalog);
	}
}

/// A second viewer reaching back over history the relay does not hold has it filled from
/// upstream; those groups are not the publisher's live feed and stay out of `drift`.
#[kio::test]
async fn a_history_fill_stays_out_of_drift() {
	for &version in VERSIONS {
		let version: Version = version.parse().unwrap();
		let registry = stats::Registry::new(Default::default());
		let chain = Chain::new(version, &registry).await;
		let remote = chain.remote().await;

		// History the relay never saw, then a live viewer from 10 s on.
		let at = chain.publish(Duration::ZERO, Duration::from_secs(10)).await;
		let mut live = remote.track("video").unwrap().subscribe(None).await.unwrap();
		let (at, ()) = futures::join!(chain.publish(at, Duration::from_secs(2)), read_until(&mut live, 1));

		// Every frame of a paced feed lands in the lowest bucket, each read against its own
		// timestamp rather than its group's start.
		let late = |traffic: &stats::Traffic| traffic.drift.total() - traffic.drift.buckets()[0];
		let traffic = ingress(&registry);
		assert!(traffic.drift.total() > 0, "{version}: the relay sampled the feed");
		assert_eq!(
			late(&traffic),
			0,
			"{version}: a paced feed is on time: {:?}",
			traffic.drift
		);

		let back = remote.track("video").unwrap();
		let subscription = Subscription::default()
			.with_ranges([Range::ALL])
			.with_max(Duration::from_secs(60));
		let mut history = back.subscribe(subscription).await.unwrap();
		futures::join!(chain.publish(at, Duration::from_secs(2)), async {
			let _ = kio::clock::timeout(Duration::from_secs(2), read_until(&mut history, u64::MAX)).await;
		});
		let traffic = ingress(&registry);
		assert_eq!(
			late(&traffic),
			0,
			"{version}: history is no late frame: {:?}",
			traffic.drift
		);
		drop(live);
	}
}
