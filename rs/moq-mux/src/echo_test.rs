use std::time::Duration;

use super::*;

#[test]
fn estimate_grades_duration_and_late_share_but_ignores_uplink_loss() {
	let raw = Rate::from_bps(4_000_000);
	let mut previous = Snapshot::default();
	previous.transport.uptime = Some(Duration::ZERO);
	previous.transport.lost_bytes = Some(0);
	previous.transport.sent_bytes = Some(1_000);
	previous.renditions.insert("video".into(), Default::default());
	let mut current = previous.clone();
	current.transport.uptime = Some(Duration::from_secs(1));
	current.transport.lost_bytes = Some(300);
	current.transport.sent_bytes = Some(2_000);
	current.renditions.get_mut("video").unwrap().stalls = 1;
	assert_eq!(estimate(&current, Some(&previous), raw), raw);
	current.transport.rtt = Some(Duration::from_millis(350));
	assert_eq!(estimate(&current, Some(&previous), raw), Rate::from_bps(3_000_000));
	current.transport.rtt = None;
	current.renditions.get_mut("video").unwrap().stalled = Duration::from_millis(10);
	assert_eq!(estimate(&current, Some(&previous), raw), Rate::from_bps(3_000_000));
	let video = current.renditions.get_mut("video").unwrap();
	video.frames = 100;
	video.late = 5;
	assert_eq!(estimate(&current, Some(&previous), raw), Rate::from_bps(2_000_000));
}

#[tokio::test(start_paused = true)]
async fn consumer_lifecycle_clears_stale_and_refollows_replacements() {
	let origin = crate::source::produce_origin();
	let mut echo = EchoBandwidth::new(origin.consume(), Path::new("room").unwrap()).unwrap();
	let allocator = echo.allocator();
	let probe = moq_net::broadcast::Info::new()
		.produce()
		.create_track("probe", moq_net::track::Info::default())
		.unwrap();
	let _probe_reader = probe.consume();
	let reservation = allocator.reserve(&probe.demand(), Rate::from_bps(10_000_000));
	let mut grant = reservation.consume();
	let serve = || {
		let route = origin
			.route("room/echo.echo", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = route
			.broadcast()
			.create_track(hang::echo::TRACK, moq_net::track::Info::default())
			.unwrap();
		let snapshots = moq_json::snapshot::Producer::<Snapshot>::new(track, Default::default());
		route.announce().unwrap();
		(route, snapshots)
	};
	let (route, mut snapshots) = serve();
	let mut snapshot = Snapshot::default();
	snapshot.transport.rate = Some(1_000_000);
	snapshots.update(&snapshot, moq_net::Timestamp::unscaled(0)).unwrap();
	async fn next(
		echo: &mut EchoBandwidth,
		grant: &mut moq_net::bandwidth::Consumer,
	) -> Result<Option<Rate>, moq_net::Error> {
		kio::wait(|w| {
			assert!(echo.poll_run(w).is_pending());
			grant.poll_changed(w)
		})
		.await
	}
	assert_eq!(
		next(&mut echo, &mut grant).await.unwrap(),
		Some(Rate::from_bps(1_000_000))
	);
	let second = origin.route("room/other.echo", Default::default()).unwrap();
	assert_eq!(
		next(&mut echo, &mut grant).await.unwrap(),
		None,
		"fan-out disengages the cap"
	);
	drop(second);
	assert_eq!(
		next(&mut echo, &mut grant).await.unwrap(),
		Some(Rate::from_bps(1_000_000))
	);

	let at = kio::clock::now();
	snapshot.transport.rate = None;
	for (index, rtt, expected) in [(1, 350, 750_000), (2, 800, 500_000), (3, 0, 1_000_000)] {
		kio::clock::sleep(Duration::from_secs(1)).await;
		snapshot.transport.rtt = Some(Duration::from_millis(rtt));
		snapshots
			.update(&snapshot, moq_net::Timestamp::unscaled(index))
			.unwrap();
		assert_eq!(
			next(&mut echo, &mut grant).await.unwrap(),
			Some(Rate::from_bps(expected))
		);
	}
	assert_eq!(next(&mut echo, &mut grant).await.unwrap(), None);
	assert_eq!(at.elapsed(), hang::health::Thresholds::default().stale);
	let _ = snapshots.finish().unwrap();
	drop(route);

	let (replacement, mut snapshots) = serve();
	snapshot.transport.rate = Some(2_000_000);
	snapshots.update(&snapshot, moq_net::Timestamp::unscaled(0)).unwrap();
	assert_eq!(
		next(&mut echo, &mut grant).await.unwrap(),
		Some(Rate::from_bps(2_000_000))
	);
	drop(replacement);
	assert_eq!(next(&mut echo, &mut grant).await.unwrap(), None);
}
