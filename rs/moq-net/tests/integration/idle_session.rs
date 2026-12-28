//! An idle viewer session costs its server nothing per tick: no driver wakes and
//! no transport stats reads while nothing moves. A server holds thousands of these,
//! so a fixed-interval timer per session adds up to whole cores.

use crate::support;

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};

use moq_net::{Version, bandwidth::Rate, origin};
use support::harness::{DriverWork, MockConnectOptions, MockPair, connect_mock};
use support::mock::MockStats;

const VERSIONS: [&str; 2] = ["moq-lite-06", "moq-lite-07"];

const IDLE: Duration = Duration::from_secs(60);

/// PROBE refreshes an unchanged report this often.
const PROBE_MAX_AGE: Duration = Duration::from_secs(10);

const STATS: MockStats = MockStats {
	estimated_send_rate: Some(1_000_000),
	rtt: Some(Duration::from_millis(40)),
};

/// A viewer session whose server publishes `origin`, with the viewer's PROBE
/// stream open (as a browser viewer keeps one) and its first report received.
async fn viewer(
	version: &str,
	origin: &origin::Producer,
	work: Option<DriverWork>,
) -> (MockPair, moq_net::bandwidth::Consumer) {
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(origin.consume());
	// Driven, so its readers' interests reach the session and the viewer asks for what
	// the server publishes.
	let (subscribe, driver) = origin::Producer::new(origin::Config::new(std::num::NonZeroU64::new(2).unwrap()));
	support::harness::spawn(driver);
	options.client_subscribe = Some(subscribe);
	options.stats = STATS;
	options.server_work = work;
	let pair = connect_mock(options).await;

	let mut probe = pair.client.recv_bandwidth().expect("lite carries PROBE");
	assert_eq!(probe.changed().await.unwrap(), Some(Rate::from_bps(1_000_000)));
	kio::clock::sleep(Duration::from_secs(1)).await;
	(pair, probe)
}

fn origin() -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(1).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	origin
}

#[kio::test]
async fn idle_viewer_does_not_wake_the_server() {
	for version in VERSIONS {
		let origin = origin();
		let work = DriverWork::default();
		let (_pair, _probe) = viewer(version, &origin, Some(work.clone())).await;

		let (start_polls, start_reads) = (work.polls(), work.stats_reads());
		assert!(start_polls > 0, "the requested poll counter must observe the handshake");
		kio::clock::sleep(IDLE).await;
		let polls = work.polls() - start_polls;
		let reads = work.stats_reads() - start_reads;

		// Nothing moves, so the only work left is the max-age refresh: one sample and
		// one driver poll each. The deadline fires and re-arms inside that poll.
		let refreshes = (IDLE.as_secs() / PROBE_MAX_AGE.as_secs()) as usize;
		assert!(reads <= refreshes, "{version}: {reads} stats reads over {IDLE:?}");
		assert!(polls <= refreshes, "{version}: {polls} driver polls over {IDLE:?}");
	}
}

/// The flip side: a session the server is doing work for samples as it goes, so a
/// moved estimate reaches the viewer with that work, not at the next max age.
#[kio::test]
async fn busy_viewer_sees_the_estimate_move() {
	for version in VERSIONS {
		let origin = origin();
		let (pair, mut probe) = viewer(version, &origin, None).await;

		pair.server_transport.set_stats(MockStats {
			estimated_send_rate: Some(2_000_000),
			..STATS
		});
		// Server work for this session: announcing a broadcast to the viewer.
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();

		let moved = kio::clock::timeout(Duration::from_millis(1), probe.changed()).await;
		assert_eq!(
			moved.expect("reported with the work").unwrap(),
			Some(Rate::from_bps(2_000_000)),
			"{version}"
		);
	}
}

/// The send estimate's sampling interval.
const SAMPLE: Duration = Duration::from_millis(100);

/// A transport estimate demanded locally still costs one poll per sampling deadline.
#[kio::test]
async fn ietf_stats_refresh_costs_one_driver_poll() {
	for version in ["moq-transport-22", "moq-transport-23"] {
		let work = DriverWork::default();
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.stats = STATS;
		options.server_work = Some(work.clone());
		let pair = connect_mock(options).await;
		let _bandwidth = pair.server.send_bandwidth().expect("transport estimate");
		// Open and close the window halfway between sampling deadlines, so no deadline ties
		// either edge and the schedule cannot move a sample across it. The deadlines fall on
		// whole `SAMPLE` steps from the `send_bandwidth()` call, at the zero-latency connect.
		kio::clock::sleep(Duration::from_secs(1) + SAMPLE / 2).await;
		let (start_polls, start_reads) = (work.polls(), work.stats_reads());
		kio::clock::sleep(SAMPLE * 100).await;
		let polls = work.polls() - start_polls;
		let reads = work.stats_reads() - start_reads;
		assert_eq!(reads, 100, "{version}: one sample per 100 ms");
		assert_eq!(polls, reads, "{version}: one poll per refresh");
	}
}

/// A read reports when the transport counters were sampled on the runtime's clock, so a diff of
/// two reads can span the samples' times rather than the reads'.
#[kio::test]
async fn stats_stamp_their_sample() {
	for version in VERSIONS {
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.stats = STATS;
		let pair = connect_mock(options).await;
		let first = pair.client.stats().at;
		kio::clock::sleep(Duration::from_secs(3)).await;
		let second = pair.client.stats().at;
		let age = kio::clock::Instant::now().duration_since(second);
		assert!(
			second >= first,
			"{version}: a later read never goes back: {first:?} then {second:?}"
		);
		assert!(
			age >= Duration::from_secs(2),
			"{version}: a sample nobody refreshed keeps its stamp as the clock moves: {age:?}"
		);
	}
}

/// A transport whose metrics read the session's stats must not deadlock the session's end: the
/// final sample is taken before the stats cell is locked.
#[kio::test]
async fn ending_reads_the_transport_outside_the_stats_lock() {
	for version in VERSIONS {
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.stats = STATS;
		let pair = connect_mock(options).await;
		let session = pair.server.clone();
		let armed = Arc::new(AtomicBool::new(false));
		let reads = Arc::new(AtomicUsize::new(0));
		pair.server_transport.on_stats({
			let (armed, reads) = (armed.clone(), reads.clone());
			move || {
				if armed.load(Ordering::Relaxed) {
					let _ = session.stats();
					reads.fetch_add(1, Ordering::Relaxed);
				}
			}
		});

		armed.store(true, Ordering::Relaxed);
		pair.client
			.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
		kio::clock::timeout(Duration::from_secs(10), pair.server.closed())
			.await
			.unwrap_or_else(|_| panic!("{version}: the session's end deadlocked on the stats cell"));
		assert!(
			reads.load(Ordering::Relaxed) > 0,
			"{version}: the end read the transport's metrics"
		);
	}
}

/// The session and stats snapshots are not demand; only held consumers open PROBE.
#[kio::test]
async fn probe_follows_consumer_lifetime() {
	for version in VERSIONS {
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.stats = STATS;
		let pair = connect_mock(options).await;
		let probe_count = || {
			pair.client_transport
				.bidi_types()
				.iter()
				.filter(|&&kind| kind == 4)
				.count()
		};
		let _ = pair.client.stats();
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(probe_count(), 0, "{version}: an idle session must not open PROBE");

		let mut first = pair.client.recv_bandwidth().unwrap();
		assert_eq!(first.changed().await.unwrap(), Some(Rate::from_bps(1_000_000)));
		assert_eq!(probe_count(), 1, "{version}");
		let second = first.clone();
		let standing = || pair.client_transport.open_bidis(4);
		drop(first);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(standing(), 1, "{version}: a clone still needs PROBE");
		drop(second);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(standing(), 0, "{version}: last drop ends PROBE");
		let mut resumed = pair.client.recv_bandwidth().unwrap();
		assert_eq!(resumed.peek(), None, "{version}: an unused estimate is cleared");
		assert_eq!(resumed.changed().await.unwrap(), Some(Rate::from_bps(1_000_000)));
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(probe_count(), 2, "{version}: demand can resume");
	}
}

/// Like PROBE's, an unused send estimate is cleared: a reader that returns waits for a fresh
/// sample instead of acting on one taken before it left.
#[kio::test]
async fn send_estimate_resumes_with_a_fresh_sample() {
	for version in VERSIONS {
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.stats = STATS;
		let pair = connect_mock(options).await;
		let mut first = pair.server.send_bandwidth().expect("transport estimate");
		assert_eq!(first.changed().await.unwrap(), Some(Rate::from_bps(1_000_000)));
		// Long enough for the sampler to run for it, then to see it gone.
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(first);
		kio::clock::sleep(Duration::from_secs(1)).await;
		pair.server_transport.set_stats(MockStats {
			estimated_send_rate: Some(2_000_000),
			..STATS
		});
		let mut resumed = pair.server.send_bandwidth().unwrap();
		assert_eq!(resumed.peek(), None, "{version}: an unused estimate is cleared");
		assert_eq!(resumed.changed().await.unwrap(), Some(Rate::from_bps(2_000_000)));
	}
}

/// A PROBE-driven sample leaves an idle send estimate cleared: nothing refreshes it there once
/// PROBE closes.
#[kio::test]
async fn probe_samples_leave_the_idle_send_estimate_cleared() {
	for version in VERSIONS {
		let origin = origin();
		let (pair, mut probe) = viewer(version, &origin, None).await;
		let first = pair.server.send_bandwidth().expect("transport estimate");
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(first);
		kio::clock::sleep(Duration::from_secs(1)).await;

		pair.server_transport.set_stats(MockStats {
			estimated_send_rate: Some(2_000_000),
			..STATS
		});
		// Server work for this session samples for PROBE.
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();
		assert_eq!(
			probe.changed().await.unwrap(),
			Some(Rate::from_bps(2_000_000)),
			"{version}"
		);

		let resumed = pair.server.send_bandwidth().unwrap();
		assert_eq!(
			resumed.peek(),
			None,
			"{version}: a PROBE sample refilled the idle estimate"
		);
	}
}

/// A PROBE sample taken before any send reader clears the setup seed too.
#[kio::test]
async fn probe_samples_clear_the_setup_seed() {
	for version in VERSIONS {
		let origin = origin();
		let (pair, mut probe) = viewer(version, &origin, None).await;
		pair.server_transport.set_stats(MockStats {
			estimated_send_rate: Some(2_000_000),
			..STATS
		});
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();
		assert_eq!(
			probe.changed().await.unwrap(),
			Some(Rate::from_bps(2_000_000)),
			"{version}"
		);

		let first = pair.server.send_bandwidth().unwrap();
		assert_eq!(first.peek(), None, "{version}: the setup seed outlived a PROBE sample");
	}
}

/// A stats tick reads the transport's wire counters and adds no sampler timer or session wake.
#[kio::test]
async fn wire_collection_never_arms_the_idle_sampler() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let registry = moq_net::stats::Registry::new(Default::default());
		let work = DriverWork::default();
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.server_stats = registry
			.tier(Default::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
		options.server_work = Some(work.clone());
		let pair = connect_mock(options).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		let (start_polls, start_reads) = (work.polls(), work.stats_reads());
		// The report runs on this task, never inside a probe poll, so every transport read counts.
		let start_transport_reads = pair.server_transport.stats_reads();
		for tick in 1..=60 {
			pair.server_transport.wire().set_sent_bytes(tick);
			pair.server_transport.wire().set_received_bytes(tick * 2);
			let mut report = moq_net::stats::Report::default();
			registry.report(&mut report, moq_net::clock::Instant::now());
			assert_eq!(
				(report.sessions[0].presence.wire_tx, report.sessions[0].presence.wire_rx),
				(tick, tick * 2)
			);
			kio::clock::sleep(Duration::from_secs(1)).await;
		}
		assert_eq!(work.polls(), start_polls, "{version}: a tick woke the session");
		assert_eq!(work.stats_reads(), start_reads, "{version}: a tick armed the sampler");
		assert_eq!(
			pair.server_transport.stats_reads(),
			start_transport_reads,
			"{version}: a tick read the transport's stats"
		);
	}
}

over_a_link!(
	busy_viewer_sees_the_estimate_move,
	ending_reads_the_transport_outside_the_stats_lock,
	idle_viewer_does_not_wake_the_server,
	probe_follows_consumer_lifetime,
	probe_samples_leave_the_idle_send_estimate_cleared,
	send_estimate_resumes_with_a_fresh_sample,
);

/// Sessions sharing one allocator feed it their estimates only while subscribed to a track
/// reserved there, and the best of them sets the rate, at once and with nothing polled: a
/// viewer that pauses stops counting, though it still reads the catalog.
#[kio::test]
async fn a_shared_allocator_follows_its_best_reader() {
	const RATES: [u64; 2] = [1_000_000, 5_000_000];
	let soon = Duration::from_millis(1);
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let origin = origin();
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let video = broadcast.broadcast().create_track("video", info.clone()).unwrap();
		let _catalog = broadcast.broadcast().create_track("catalog", info).unwrap();
		broadcast.announce().unwrap();
		let allocator = moq_net::bandwidth::Allocator::unlimited();
		let reservation = allocator.reserve(&video.demand(), Rate::from_bps(10_000_000));

		let mut viewers = Vec::new();
		for (hop, rate) in (2..).zip(RATES) {
			let config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
			let (subscribe, driver) = origin::Producer::new(config);
			support::harness::spawn(driver);
			let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
			options.server_publish = Some(origin.consume());
			options.client_subscribe = Some(subscribe.clone());
			options.stats = MockStats {
				estimated_send_rate: Some(rate),
				..STATS
			};
			options.server_allocator = Some(allocator.clone());
			let pair = connect_mock(options).await;
			let remote = subscribe.consume().request("live", None).await.expect("resolves");
			let catalog = remote.track("catalog").unwrap().subscribe(None).await.unwrap();
			viewers.push((pair, remote, catalog));
		}
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(reservation.rate(), None, "{version}: only catalogs are read");
		for (pair, ..) in &viewers {
			let estimate = pair.server.send_bandwidth().expect("transport estimate");
			assert_eq!(estimate.peek(), None, "{version}: sampled for nothing");
		}

		let slow = viewers[0].1.track("video").unwrap().subscribe(None).await.unwrap();
		kio::clock::sleep(soon).await;
		assert_eq!(reservation.rate(), Some(Rate::from_bps(RATES[0])), "{version}: alone");
		let fast = viewers[1].1.track("video").unwrap().subscribe(None).await.unwrap();
		kio::clock::sleep(soon).await;
		assert_eq!(
			reservation.rate(),
			Some(Rate::from_bps(RATES[1])),
			"{version}: the best"
		);

		drop(fast);
		kio::clock::sleep(soon).await;
		assert_eq!(
			reservation.rate(),
			Some(Rate::from_bps(RATES[0])),
			"{version}: it paused"
		);
		drop(slow);
		kio::clock::sleep(soon).await;
		assert_eq!(reservation.rate(), None, "{version}: all paused");

		let _fast = viewers[1].1.track("video").unwrap().subscribe(None).await.unwrap();
		kio::clock::sleep(soon).await;
		assert_eq!(
			reservation.rate(),
			Some(Rate::from_bps(RATES[1])),
			"{version}: it resumed"
		);
		viewers[1]
			.0
			.client
			.abort(moq_net::Error::Session(moq_net::SessionError::Cancel));
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(reservation.rate(), None, "{version}: it left");
	}
}
