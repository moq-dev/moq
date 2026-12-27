use super::*;
use crate::{
	Path, frame,
	frame::Frame,
	stats::{Registry, Report, SessionInfo, Traffic},
	track,
};

fn viewer(info: track::Info) -> (Registry, track::Producer, track::Subscriber) {
	let registry = Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(SessionInfo::new(Path::empty()))
		.with_peer_acks(true);
	let track = track::Producer::new(Default::default(), "video", info);
	let sub = track
		.consume()
		.with_stats(session.egress(Path::from_static("live")))
		.subscribe(None);
	let std::task::Poll::Ready(Ok(sub)) = sub.poll_ok(&kio::Waiter::noop()) else {
		panic!("track ready")
	};
	(registry, track, sub)
}

fn report(registry: &Registry) -> Traffic {
	let mut report = Report::default();
	registry.report(&mut report, kio::clock::now());
	report.traffic[0].publisher
}

fn frame(ms: u64, bytes: usize) -> Frame {
	Frame::new(Timestamp::from_millis(ms).unwrap(), vec![0; bytes])
}

#[kio::test]
async fn snapshots_sample_live_viewers_once_between_reports() {
	let (registry, track, _sub) = viewer(track::Info::timed());
	let mut group = track.append_group(frame(0, 7)).unwrap();
	kio::clock::sleep(Duration::from_millis(80)).await;
	let lag = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == crate::stats::Role::Publisher)
			.unwrap()
			.2
			.lag
	};
	assert_eq!(lag().buckets(), &[0, 7, 0, 0, 0, 0, 0, 0]);
	assert_eq!(lag().total(), 7);
	group.write_frame(frame(300, 3)).unwrap();
	assert_eq!(lag().buckets(), &[0, 7, 0, 3, 0, 0, 0, 0]);
	assert_eq!(report(&registry).lag, lag());
}

#[kio::test]
async fn viewer_lag_charges_only_active_intervals_including_close() {
	let (registry, track, sub) = viewer(track::Info::timed());
	let mut group = track.append_group(frame(0, 2)).unwrap();
	kio::clock::sleep(Duration::from_millis(80)).await;
	assert_eq!(report(&registry).lag.buckets()[1], 2);
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert_eq!(report(&registry).lag.total(), 2);
	group.write_frame(frame(0, 3)).unwrap();
	kio::clock::sleep(Duration::from_millis(30)).await;
	drop(sub);
	group.write_frame(frame(0, 7)).unwrap();
	assert_eq!(report(&registry).lag.buckets(), &[0, 2, 3, 0, 0, 0, 0, 0]);
	assert!(
		registry
			.snapshot()
			.traffic()
			.iter()
			.any(|(_, _, traffic)| traffic.lag.total() == 5)
	);
}

#[kio::test]
async fn viewer_lag_resets_the_edge_at_a_new_group_and_ignores_late_old_frames() {
	// The local producer refuses overlapping group spans. Exercise the sampler
	// directly with the observations from a misbehaving publisher.
	let counters = Arc::new(TierCounters::default());
	let produced = Produced::default();
	let frontier = Frontier::open(&counters);
	frontier.follow(Some(produced.clone()));
	let record = |group, ms, size| {
		let time = Timestamp::from_millis(ms).unwrap();
		produced.record(group, time, time, size);
	};
	record(0, 0, 2);
	record(0, 60000, 3);
	record(0, 20, 1);
	frontier.sample(kio::clock::now());
	assert_eq!(counters.publisher.snapshot().lag.buckets()[7], 6);
	record(100, 100, 4);
	record(0, 60001, 5);
	frontier.sample(kio::clock::now());
	assert_eq!(counters.publisher.snapshot().lag.buckets(), &[0, 0, 9, 0, 0, 0, 0, 6]);
}

#[test]
fn viewer_lag_weighs_arriving_chunks_and_excludes_untimed_tracks() {
	for timed in [true, false] {
		let info = if timed {
			track::Info::timed()
		} else {
			track::Info::default()
		};
		let (registry, track, sub) = viewer(info);
		let mut frame = track
			.append_next()
			.unwrap()
			.create_frame(frame::Info {
				timestamp: if timed { Timestamp::ZERO } else { Timestamp::unscaled(0) },
				size: 10,
			})
			.unwrap();
		frame.write(vec![1; 4]).unwrap();
		assert_eq!(report(&registry).lag.total(), if timed { 4 } else { 0 });
		frame.write(vec![1; 6]).unwrap();
		frame.finish().unwrap().finish().unwrap();
		drop(sub);
		assert_eq!(report(&registry).lag.total(), if timed { 10 } else { 0 });
	}
}

#[test]
fn viewer_lag_weighs_compressed_frames_once_at_commit() {
	let info = track::Info::timed().with_compression(track::Compression::Deflate);
	let (registry, track, _sub) = viewer(info);
	let group = track.append_group(frame(0, 1024)).unwrap();
	let first = report(&registry).lag.total();
	assert!((1..1024).contains(&first));
	let mut chunked = group
		.create_frame(frame::Info {
			timestamp: Timestamp::ZERO,
			size: 1024,
		})
		.unwrap();
	chunked.write(vec![0; 1024]).unwrap();
	assert_eq!(report(&registry).lag.total(), first);
	chunked.finish().unwrap().finish().unwrap();
	assert!((first + 1..first + 1024).contains(&report(&registry).lag.total()));
}

#[test]
fn viewer_lag_preserves_unwind_safe_handles() {
	fn check<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	check::<crate::track::Fetching>();
	check::<crate::group::Consumer>();
	check::<Produced>();
	check::<Frontier>();
}

#[kio::test]
async fn viewer_lag_weighs_each_viewer_until_its_own_close() {
	let counters = Arc::new(TierCounters::default());
	let produced = Produced::default();
	let record = |ms, bytes| {
		let time = Timestamp::from_millis(ms).unwrap();
		produced.record(0, time, time, bytes);
		time
	};
	record(0, 100);
	let fast = Frontier::open(&counters);
	fast.follow(Some(produced.clone()));
	let slow = Frontier::open(&counters);
	slow.follow(Some(produced.clone()));
	let first = record(100, 3);
	fast.ack(0, first);
	kio::clock::sleep(Duration::from_millis(60)).await;
	fast.close();
	record(500, 7);
	// A stream still holds the closed viewer. Only the live viewer gets
	// the bytes produced since close.
	counters.frontiers.sample(kio::clock::now());
	assert_eq!(counters.publisher.snapshot().lag.buckets(), &[3, 0, 0, 0, 10, 0, 0, 0]);
	drop(fast);
	drop(slow);
	assert_eq!(counters.publisher.snapshot().lag.total(), 13);
}

#[kio::test]
async fn viewer_lag_close_precedes_late_acks_and_the_next_report() {
	let counters = Arc::new(TierCounters::default());
	let produced = Produced::default();
	let frontier = Frontier::open(&counters);
	frontier.follow(Some(produced.clone()));
	let write = || produced.record(0, Timestamp::ZERO, Timestamp::ZERO, 5);
	write();
	kio::clock::sleep(Duration::from_millis(120)).await;
	frontier.sample(kio::clock::now());
	write();
	frontier.ack(0, Timestamp::ZERO);
	frontier.sample(kio::clock::now());
	write();
	kio::clock::sleep(Duration::from_millis(70)).await;
	frontier.close();
	let at_close = counters.publisher.snapshot().lag;
	frontier.ack(0, Timestamp::ZERO);
	write();
	counters.frontiers.sample(kio::clock::now());
	assert_eq!(counters.publisher.snapshot().lag.buckets(), &[5, 5, 5, 0, 0, 0, 0, 0]);
	assert_eq!(counters.publisher.snapshot().lag, at_close);
}

#[cfg(feature = "async")]
#[kio::test]
async fn viewer_lag_counts_a_fill_past_the_live_edge() {
	let (registry, track, _sub) = viewer(track::Info::timed());
	let requests = track.requests();
	track.append_group(frame(0, 2)).unwrap().finish().unwrap();
	let fetch = track.consume().fetch_group(100, None);
	let fill = requests.requested_fill_group().await.unwrap();
	let mut group = fill.accept(None).unwrap().unwrap();
	group.write_frame(frame(100, 9)).unwrap();
	group.finish().unwrap();
	fetch.await.unwrap();
	assert_eq!(report(&registry).lag.buckets()[2], 11);
}

#[kio::test]
async fn viewer_lag_an_empty_streamed_frame_moves_the_edge_without_weight() {
	let (registry, track, _sub) = viewer(track::Info::timed());
	let mut first = track.append_group(frame(0, 2)).unwrap();
	track
		.append_frame(frame::Info {
			timestamp: Timestamp::from_millis(1000).unwrap(),
			size: 0,
		})
		.unwrap()
		.finish()
		.unwrap()
		.finish()
		.unwrap();
	first.write_frame(frame(500, 3)).unwrap();
	assert_eq!(report(&registry).lag.buckets()[5], 5);
}

#[cfg(feature = "async")]
#[test]
fn viewer_lag_excludes_filled_history() {
	for info in [
		track::Info::timed(),
		track::Info::timed().with_compression(track::Compression::Deflate),
	] {
		let (registry, mut track, _sub) = viewer(info);
		let requests = track.requests();
		track.start_at(100).unwrap();
		track.create_group(frame(100, 2)).unwrap().finish().unwrap();
		let live = report(&registry).lag;
		assert!(live.total() > 0);
		let _fetch = track.consume().fetch_group(0, None);
		let std::task::Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("expected historical fill");
		};
		let mut history = fill.accept(0, None).unwrap().unwrap();
		history.write_frame(frame(0, 9)).unwrap();
		let mut batch = frame::Buffer::<2>::new();
		batch.push(frame(1, 8)).unwrap();
		batch.push(frame(2, 7)).unwrap();
		history.write_frames(&mut batch).unwrap();
		let mut partial = history
			.create_frame(frame::Info {
				size: 6,
				timestamp: Timestamp::from_millis(3).unwrap(),
			})
			.unwrap();
		partial.write(vec![0; 3]).unwrap();
		partial.write(vec![0; 3]).unwrap();
		partial.finish().unwrap().finish().unwrap();
		assert_eq!(report(&registry).lag, live);
	}
}
