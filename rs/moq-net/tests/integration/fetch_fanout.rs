//! A relay fetches each group's payload upstream once, independently of how many
//! viewers ask for it, and keeps serving the cached copy after a reader leaves.

use crate::support;
use moq_net::frame::Frame;
use moq_net::{Version, origin, track};
use std::time::Duration;
use support::AppendNext as _;
use support::harness::{MockConnectOptions, connect_mock};

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	origin
}

#[kio::test]
async fn sequential_viewers_share_the_relays_fetched_groups() {
	for version in ["moq-lite-07"] {
		let version: Version = version.parse().unwrap();
		let publisher = origin(1);
		let broadcast = publisher.route("room", origin::RouteOptions::default()).unwrap();
		let track = broadcast
			.broadcast()
			// A max age past the test's end: the relay serves each group it fetched until then.
			.create_track(
				"video",
				track::Info::default()
					.with_timescale(moq_net::Timescale::MILLI)
					.with_max_age(Duration::from_secs(10)),
			)
			.unwrap();
		let relay = origin(2);
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.clone());
		let upstream = connect_mock(options).await;
		let mut viewers = Vec::new();
		for i in 0..64 {
			let viewer = origin(3 + i);
			let mut options = MockConnectOptions::new(version);
			options.server_publish = Some(relay.consume());
			options.client_subscribe = Some(viewer.clone());
			let pair = connect_mock(options).await;
			let remote = viewer
				.consume()
				.follow("room", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			viewers.push((viewer, pair, remote));
		}
		for round in 0..3 {
			let group = track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(round * 1000).unwrap(),
					b"payload".as_ref(),
				))
				.unwrap();
			let key = group.start;
			group.finish().unwrap();
			for (i, (_, _, remote)) in viewers.iter().enumerate() {
				let mut group = remote.track("video").unwrap().fetch_group(key, None).await.unwrap();
				assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"payload");
				assert!(group.read_frame().await.unwrap().is_none());
				// Lite-07 fetches with a one-shot SUBSCRIBE (2).
				let fetches = upstream
					.client_transport
					.bidi_types()
					.into_iter()
					.filter(|kind| *kind == 2)
					.count();
				assert_eq!(fetches, round as usize + 1, "{version}: viewer {i}, group {key}");
			}
			kio::clock::sleep(Duration::from_secs(1)).await;
		}
		let types = upstream.client_transport.bidi_types();
		assert_eq!(
			types.iter().filter(|kind| **kind == 6).count(),
			1,
			"metadata is learned once"
		);
		assert!(!types.contains(&3), "lite-07 must never send FETCH");
		assert!(track.subscription().is_none());
	}
}

#[kio::test]
async fn repeated_complete_fetch_through_lite06_relay() {
	let fanned = fanned("moq-lite-06", "moq-lite-07", 2, 1).await;
	fetch_whole(&fanned.viewers[0], 0, "moq-lite-06").await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	fetch_whole(&fanned.viewers[0], 0, "moq-lite-06").await;
	fetch_whole(&fanned.viewers[0], 1, "moq-lite-06").await;
}

/// A relay asks its upstream once for each group a viewer fetches the moment it is written,
/// past what the relay's copy knows: the request the read makes, never a fill beside it.
#[kio::test]
async fn a_group_fetched_as_written_is_asked_upstream_once() {
	// Lite-07 asks with a bounded SUBSCRIBE (2).
	let version: Version = "moq-lite-07".parse().unwrap();
	let kind = 2;
	let publisher = origin(1);
	let broadcast = publisher.route("room", origin::RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	let relay = origin(2);
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(relay.clone());
	let upstream = connect_mock(options).await;
	let viewer = origin(3);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(viewer.clone());
	let _downstream = connect_mock(options).await;
	let remote = viewer
		.consume()
		.follow("room", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	for round in 0..5 {
		let mut group = track.append_next(b"payload".as_ref()).unwrap();
		let key = group.start;
		for _ in 1..4 {
			group
				.write_frame(Frame::new(
					moq_net::Timestamp::from_millis(key).unwrap(),
					b"payload".as_ref(),
				))
				.unwrap();
		}
		group.finish().unwrap();
		let mut group = remote.track("video").unwrap().fetch_group(key, None).await.unwrap();
		while group.read_frame().await.unwrap().is_some() {}
		// A live SUBSCRIBE can carry the next group by UPDATE. Let the completed
		// request retire so each round counts a distinct bounded stream.
		drop(group);
		upstream.server_transport.retired_bidis(kind, round + 1).await;
		let asked = (upstream.server_transport.bidi_types().into_iter())
			.filter(|found| *found == kind)
			.count();
		assert_eq!(asked, round + 1, "{version}: group {key}");
	}
}

/// A publisher with groups `0..count` of a track written, a relay subscribing to it on `up`,
/// and `viewers` viewers of the relay on `down`.
struct Fanned {
	track: track::Producer,
	relay: origin::Producer,
	upstream: support::harness::MockPair,
	viewers: Vec<moq_net::broadcast::Consumer>,
	_held: (
		origin::Producer,
		origin::Route,
		Vec<(origin::Producer, support::harness::MockPair)>,
	),
}

async fn fanned(up: &str, down: &str, count: u64, viewers: usize) -> Fanned {
	fanned_with_age(up, down, count, viewers, None).await
}

async fn fanned_with_age(up: &str, down: &str, count: u64, viewers: usize, max_age: Option<Duration>) -> Fanned {
	let publisher = origin(1);
	let broadcast = publisher.route("room", origin::RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(max_age),
		)
		.unwrap();
	for _ in 0..count {
		let group = track.append_next(b"payload".as_ref()).unwrap();
		group.finish().unwrap();
	}
	let relay = origin(2);
	let mut options = MockConnectOptions::new(up.parse().unwrap());
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(relay.clone());
	options.latency = Duration::from_millis(50);
	let upstream = connect_mock(options).await;
	let mut held = Vec::new();
	let mut remotes = Vec::new();
	for i in 0..viewers {
		let viewer = origin(3 + i as u64);
		let mut options = MockConnectOptions::new(down.parse().unwrap());
		options.server_publish = Some(relay.consume());
		options.client_subscribe = Some(viewer.clone());
		options.latency = Duration::from_millis(50);
		let pair = connect_mock(options).await;
		remotes.push(followed(&viewer).await);
		held.push((viewer, pair));
	}
	Fanned {
		track,
		relay,
		upstream,
		viewers: remotes,
		_held: (publisher, broadcast, held),
	}
}

/// The broadcast `origin` reaches.
async fn followed(origin: &origin::Producer) -> moq_net::broadcast::Consumer {
	origin
		.consume()
		.follow("room", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap()
}

/// Fetch group `key` through `remote` and read it whole, failing on a stall.
async fn fetch_whole(remote: &moq_net::broadcast::Consumer, key: u64, name: &str) {
	let fetching = remote.track("video").unwrap().fetch_group(key, None);
	let mut group = kio::clock::timeout(Duration::from_secs(5), fetching)
		.await
		.unwrap_or_else(|_| panic!("{name}: the fetch of group {key} stalled"))
		.unwrap();
	assert_eq!(group.start, key, "{name}");
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"payload");
	assert!(group.read_frame().await.unwrap().is_none());
}

/// Read the groups `keys` from `reader` in order, failing on a stall.
async fn read_groups(reader: &mut track::Subscriber, keys: std::ops::Range<u64>, name: &str) {
	for key in keys {
		let group = kio::clock::timeout(Duration::from_secs(5), reader.recv_group())
			.await
			.unwrap_or_else(|_| panic!("{name}: group {key} never arrived"))
			.unwrap()
			.unwrap();
		assert_eq!(group.start, key, "{name}");
	}
}

/// A relay whose upstream subscription covers only some groups fills a lite-07 viewer's fetch
/// of a group it leaves out, which that subscription never delivers.
#[kio::test]
async fn a_fetch_outside_the_relays_subscription_is_filled() {
	let up = "moq-lite-07";
	let fanned = fanned(up, up, 3, 2).await;
	// Group 0 alone, by time, so the relay subscribes upstream for it and learns of group 2.
	let mut reader = fanned.viewers[0]
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_ranges([support::keys(0..=0)]))
		.await
		.unwrap();
	read_groups(&mut reader, 0..1, up).await;
	fetch_whole(&fanned.viewers[1], 1, up).await;
	drop(reader);
}

/// A relay copy no reader subscribes to any more, still held by a fetch of its own, answers a
/// lite-07 viewer's fetch of a group it holds.
#[kio::test]
async fn an_idle_relay_copy_answers_a_fetch() {
	let up = "moq-lite-07";
	let fanned = fanned(up, up, 4, 2).await;
	// Asked of nothing that answers, so the relay's fetch of a later group holds its copy.
	let _requests = fanned.track.requests();
	let mut reader = fanned.viewers[0]
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_ranges([support::keys(0..)]))
		.await
		.unwrap();
	while kio::clock::timeout(Duration::from_secs(5), reader.recv_group())
		.await
		.unwrap_or_else(|_| panic!("{up}: group 3 never arrived"))
		.unwrap()
		.unwrap()
		.start < 3
	{}
	let held = followed(&fanned.relay).await.track("video").unwrap();
	let holding = kio::clock::sim::spawn(async move { held.fetch_group(9, None).await.map(|_| ()) });
	drop(reader);
	kio::clock::sleep(Duration::from_secs(1)).await;
	let sent = fanned.upstream.client_transport.uni_writes(0).len();
	fetch_whole(&fanned.viewers[1], 3, up).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	// Lite-07 sends each group on a stream of type 0: the copy's own served it.
	assert_eq!(
		fanned.upstream.client_transport.uni_writes(0).len(),
		sent,
		"{up}: asked upstream again"
	);
	holding.abort();
}

/// A relay fetch of history its copy holds counts in no demand, so it never widens the copy's
/// upstream subscription, which feeds only later groups.
#[kio::test]
async fn a_fetch_of_history_the_relay_holds_asks_nothing_upstream() {
	let up = "moq-lite-07";
	let fanned = fanned(up, up, 4, 2).await;
	fanned.upstream.server_transport.record_bidi_writes();
	let mut reader = fanned.viewers[0]
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_ranges([support::keys(0..)]))
		.await
		.unwrap();
	let mut got = std::collections::BTreeSet::new();
	while got.len() < 4 {
		let group = kio::clock::timeout(Duration::from_secs(5), reader.recv_group())
			.await
			.expect("groups 0 to 3 never arrived")
			.unwrap()
			.unwrap();
		got.insert(group.start);
	}
	reader
		.update(track::Subscription::default().with_ranges([support::keys(3..)]))
		.unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	let asked = fanned.upstream.server_transport.bidi_writes(2);
	assert_eq!(asked.len(), 1, "the relay's one subscription");
	let sent = fanned.upstream.client_transport.uni_writes(0).len();
	fetch_whole(&fanned.viewers[1], 1, up).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	// Lite-07 asks with a SUBSCRIBE (2) and updates it on the same stream.
	assert_eq!(fanned.upstream.server_transport.bidi_writes(2), asked, "asked upstream");
	assert_eq!(
		fanned.upstream.client_transport.uni_writes(0).len(),
		sent,
		"a group was sent again"
	);
	drop(reader);
}

/// A cold relay asks its upstream once for an older group a viewer fetches: the request the
/// read makes while the relay's copy is still requested delivers it, never a fill beside it
/// once the copy learns the group is history, however long its publisher takes to fill it.
#[kio::test]
async fn a_cold_relay_asks_upstream_once_for_an_older_group() {
	let fanned = fanned("moq-lite-07", "moq-lite-07", 0, 1).await;
	// Created through the handler, which still produces the groups below them.
	let requests = fanned.track.requests();
	for key in 4..10 {
		let group = requests
			.create_group(Frame::new(
				moq_net::Timestamp::from_millis(key).unwrap(),
				b"payload".as_ref(),
			))
			.unwrap();
		group.finish().unwrap();
	}
	let fills = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let counted = fills.clone();
	let filling = kio::clock::sim::spawn(async move {
		while let Ok(Some(fill)) = requests.requested_fill().await {
			counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			kio::clock::sleep(Duration::from_millis(500)).await;
			if let Ok(Some(mut group)) = fill.accept(3, None) {
				group
					.write_frame(Frame::new(
						moq_net::Timestamp::from_millis(3).unwrap(),
						b"payload".as_ref(),
					))
					.unwrap();
				group.finish().unwrap();
			}
		}
	});
	fetch_whole(&fanned.viewers[0], 3, "lite-07").await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	// Lite-07 asks with a bounded SUBSCRIBE (2).
	let asked = (fanned.upstream.server_transport.bidi_types().into_iter())
		.filter(|kind| *kind == 2)
		.count();
	assert_eq!(asked, 1, "the relay asked upstream again");
	let fills = fills.load(std::sync::atomic::Ordering::Relaxed);
	assert_eq!(fills, 1, "the publisher filled the group again");
	filling.abort();
}

/// A cold relay asks its upstream once for each newest group a viewer fetches as it is written:
/// the subscription the read asks for delivers it, never a fill beside it, though the relay's
/// copy sits idle with nothing reached when the first fetch arrives. The relay's reader probes
/// before its session subscribes only under a non-FIFO schedule (`KIO_SIM_SCHEDULE=random`).
#[kio::test]
async fn a_cold_relay_asks_upstream_once_for_the_newest_group() {
	let fanned = fanned("moq-lite-07", "moq-lite-07", 0, 1).await;
	// Accepted ahead of the first group, so the relay's copy is idle and unfed.
	let held = followed(&fanned.relay).await.track("video").unwrap();
	held.info().await.unwrap();
	for key in 0..3 {
		write_group(&fanned.track, key);
		fetch_whole(&fanned.viewers[0], key, "lite-07").await;
	}
	kio::clock::sleep(Duration::from_secs(1)).await;
	// Lite-07 asks with a bounded SUBSCRIBE (2), and a fill would open another.
	let asked = (fanned.upstream.server_transport.bidi_types().into_iter())
		.filter(|kind| *kind == 2)
		.count();
	assert_eq!(asked, 3, "the relay asked upstream again");
}

/// Write group `key` of `track` with one frame, as `fanned` does.
fn write_group(track: &track::Producer, key: u64) {
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(key).unwrap(),
			b"payload".as_ref(),
		))
		.unwrap();
	group.finish().unwrap();
}

/// A live reset cannot tell the relay that the publisher later skipped the group. The
/// first fetch must learn that from a fresh lite-07 subscription, the next from the cache.
#[kio::test]
async fn a_warm_relay_fetches_the_skip_of_an_open_group() {
	for key in [2000, 0] {
		let chain = fanned_with_age("moq-lite-07", "moq-lite-07", 0, 3, Some(Duration::ZERO)).await;
		let append = |key| {
			chain
				.track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(key).unwrap(),
					b"payload".as_ref(),
				))
				.unwrap()
		};
		// The single-route Drain case opens group 0 before the reader joins.
		let open = (key == 0).then(|| append(key));
		let mut live = chain.viewers[0].track("video").unwrap().subscribe(None).await.unwrap();
		let open = open.unwrap_or_else(|| append(key));
		let mut group = live.recv_group().await.unwrap().unwrap();
		assert_eq!(group.start, key);
		assert!(group.read_frame().await.unwrap().is_some());
		append(4000).finish_at(4001).unwrap();
		assert_eq!(live.recv_group().await.unwrap().unwrap().start, 4000);
		assert!(group.read_frame().await.is_err());
		open.skip();

		// One live SUBSCRIBE (2) and one recovery, even for two independent viewers.
		for viewer in &chain.viewers[1..] {
			let result = viewer.track("video").unwrap().fetch_group(key, None).await.err();
			assert!(
				matches!(result, Some(moq_net::Error::Stream(moq_net::StreamError::Skip))),
				"{result:?}"
			);
			let asks = chain.upstream.server_transport.bidi_types();
			assert_eq!(asks.iter().filter(|&&kind| kind == 2).count(), 2);
		}
	}
}

/// The same reset with no skip behind it: a bounded read asks upstream once and ends with that
/// answer, rather than wait on the verdict the live copy was lost with.
#[kio::test]
async fn a_warm_relay_answers_a_bounded_read_of_an_unskipped_open_group() {
	for key in [2000, 0] {
		let chain = fanned_with_age("moq-lite-07", "moq-lite-07", 0, 3, Some(Duration::ZERO)).await;
		let append = |key| {
			chain
				.track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(key).unwrap(),
					b"payload".as_ref(),
				))
				.unwrap()
		};
		let open = (key == 0).then(|| append(key));
		let mut live = chain.viewers[0].track("video").unwrap().subscribe(None).await.unwrap();
		let _open = open.unwrap_or_else(|| append(key));
		let mut group = live.recv_group().await.unwrap().unwrap();
		assert_eq!(group.start, key);
		assert!(group.read_frame().await.unwrap().is_some());
		append(4000).finish_at(4001).unwrap();
		assert_eq!(live.recv_group().await.unwrap().unwrap().start, 4000);
		assert!(group.read_frame().await.is_err());

		for (index, viewer) in chain.viewers[1..].iter().enumerate() {
			let mut reader = viewer
				.track("video")
				.unwrap()
				.subscribe(track::Subscription::default().with_ranges([support::keys(key..=key)]))
				.await
				.unwrap()
				.ordered();
			let item = reader.next_item().await.unwrap().unwrap();
			let track::Item::Gap { range, error, .. } = item else {
				panic!("group {key} was served");
			};
			assert_eq!(range, key..key + 1);
			assert!(
				matches!(error, moq_net::Error::Stream(moq_net::StreamError::NotFound)),
				"{error:?}"
			);
			// The live subscription, then one recovery a read: its drop speaks for no other.
			let asks = chain.upstream.server_transport.bidi_types();
			assert_eq!(asks.iter().filter(|&&kind| kind == 2).count(), index + 2);
		}
	}
}

/// A relay adds a fetch of an expired group to the subscription it already holds upstream. The
/// publisher names the group given up as it answers the range, rather than once something else
/// wakes the subscription.
#[kio::test]
async fn a_fetch_of_an_expired_group_added_to_a_subscription_is_answered() {
	for finished in [false, true] {
		let chain = fanned_with_age("moq-lite-07", "moq-lite-07", 0, 2, Some(Duration::ZERO)).await;
		let append = |key| {
			chain
				.track
				.append_group(Frame::new(
					moq_net::Timestamp::from_millis(key).unwrap(),
					b"payload".as_ref(),
				))
				.unwrap()
		};
		append(0).finish().unwrap();
		let _open = append(2000);
		if finished {
			let _ = chain.track.clone().finish().unwrap();
		}
		// Still open, so the relay's subscription for it stays.
		let _held = chain.viewers[0]
			.track("video")
			.unwrap()
			.fetch_group(2000, None)
			.await
			.unwrap();
		kio::clock::sleep(Duration::from_secs(2)).await;
		let fetch = chain.viewers[1].track("video").unwrap().fetch_group(0, None);
		let result = kio::clock::timeout(Duration::from_secs(1), fetch)
			.await
			.unwrap_or_else(|_| panic!("finished={finished}: the fetch stalled"));
		assert!(
			matches!(result, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
			"{:?}",
			result.err()
		);
	}
}

/// A relay fetch waiting on a group its upstream subscription still covers asks for it once
/// that subscription stops covering it, rather than wait on a feed that no longer brings it.
#[kio::test]
async fn a_waiting_fetch_is_asked_once_the_feed_drops_its_group() {
	let fanned = fanned("moq-lite-07", "moq-lite-07", 0, 2).await;
	// Held, so group 1 may still be created below group 2.
	let writer = fanned.track.requests();
	let write_group = |_: &track::Producer, key: u64| {
		let frame = Frame::new(moq_net::Timestamp::from_millis(key).unwrap(), b"payload".as_ref());
		writer.create_group(frame).unwrap().finish().unwrap();
	};
	write_group(&fanned.track, 0);
	write_group(&fanned.track, 2);
	let mut reader = fanned.viewers[0]
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_ranges([support::keys(0..=1), support::keys(2..)]))
		.await
		.unwrap();
	let mut got = std::collections::BTreeSet::new();
	while got.len() < 2 {
		let group = kio::clock::timeout(Duration::from_secs(5), reader.recv_group())
			.await
			.expect("groups 0 and 2 never arrived")
			.unwrap()
			.unwrap();
		got.insert(group.start);
	}
	assert_eq!(got, [0, 2].into());
	// Group 1 is not written yet, so the relay's fetch of it waits on the feed covering it.
	let remote = fanned.viewers[1].clone();
	let fetching = kio::clock::sim::spawn(async move { fetch_whole(&remote, 1, "the fetch").await });
	kio::clock::sleep(Duration::from_secs(1)).await;
	reader
		.update(track::Subscription::default().with_ranges([support::keys(0..=0), support::keys(2..)]))
		.unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	write_group(&fanned.track, 1);
	kio::clock::timeout(Duration::from_secs(5), fetching)
		.await
		.expect("the fetch stalled")
		.expect("the fetch panicked");
	drop(reader);
}

/// A relay copy whose only upstream range waits on a group past the live edge still answers a
/// fetch of an older group it does not hold: that range never delivers it, so the fetch is
/// filled rather than held until the later group is produced.
#[kio::test]
async fn a_history_fetch_beside_a_waiting_past_edge_fetch_is_filled() {
	let up = "moq-lite-07";
	let fanned = fanned(up, up, 20, 3).await;
	// The relay learns the live edge, group 19, by fetching it.
	fetch_whole(&fanned.viewers[0], 19, up).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	let past = fanned.viewers[1].track("video").unwrap().fetch_group(25, None);
	let waiting = kio::clock::sim::spawn(async move { past.await.map(|_| ()) });
	kio::clock::sleep(Duration::from_secs(1)).await;
	fetch_whole(&fanned.viewers[2], 5, up).await;
	assert!(!waiting.is_finished(), "the fetch past the edge waits for its group");
	for key in 20..=25 {
		write_group(&fanned.track, key);
	}
	kio::clock::timeout(Duration::from_secs(5), waiting)
		.await
		.expect("the fetch past the edge stalled")
		.expect("the fetch panicked")
		.expect("group 25");
}

const HEAVY: usize = 8192;

/// Write the next group of `track`: a small frame, then two large ones.
fn write_heavy(track: &track::Producer) {
	let mut group = track.append_next(vec![0u8; 16]).unwrap();
	let start = group.start;
	for index in 1..3u8 {
		let timestamp = moq_net::Timestamp::from_millis(start).unwrap();
		group.write_frame(Frame::new(timestamp, vec![index; HEAVY])).unwrap();
	}
	group.finish_at(start + 1).unwrap();
}

/// Fetch group `key`, its first `limit` frames alone if any, returning each frame's size.
async fn fetch_sizes(remote: &moq_net::broadcast::Consumer, key: u64, limit: impl Into<Option<u64>>) -> Vec<usize> {
	let limit = limit.into().and_then(std::num::NonZeroU64::new);
	let options = moq_net::group::Fetch::default().with_frame_limit(limit);
	let read = async {
		let mut group = remote.track("video").unwrap().fetch_group(key, options).await.unwrap();
		let mut sizes = Vec::new();
		while let Some(frame) = group.read_frame().await.unwrap() {
			assert_eq!(frame.payload, vec![sizes.len() as u8; frame.payload.len()]);
			sizes.push(frame.payload.len());
		}
		sizes
	};
	kio::clock::timeout(Duration::from_secs(5), read)
		.await
		.unwrap_or_else(|_| panic!("the fetch of group {key} up to {limit:?} stalled"))
}

/// A frame limit crosses the relay on its first request, before the relay knows the track, so the
/// publisher sends the first frame alone. The slice the relay caches answers a viewer asking no
/// further, and never stands in for the group.
#[kio::test]
async fn a_frame_limit_crosses_the_relay() {
	let fanned = fanned("moq-lite-07", "moq-lite-07", 0, 2).await;
	for _ in 0..3 {
		write_heavy(&fanned.track);
	}
	let [first, second] = &fanned.viewers[..] else {
		unreachable!()
	};
	let sent = async || {
		kio::clock::sleep(Duration::from_secs(1)).await;
		let sent = fanned.upstream.client_transport.uni_writes(0);
		sent.iter().map(Vec::len).collect::<Vec<_>>()
	};
	assert_eq!(fetch_sizes(first, 1, 1).await, [16]);
	let sizes = sent().await;
	assert!(sizes.len() == 1 && sizes[0] < HEAVY, "{sizes:?}");
	assert_eq!(fetch_sizes(second, 1, 1).await, [16]);
	assert_eq!(sent().await, sizes, "the relay holds the first frame");

	assert_eq!(fetch_sizes(first, 1, 2).await, [16, HEAVY]);
	let sizes = sent().await;
	assert!(sizes.len() == 2 && (HEAVY..2 * HEAVY).contains(&sizes[1]), "{sizes:?}");

	assert_eq!(fetch_sizes(second, 1, None).await, [16, HEAVY, HEAVY]);
	let sizes = sent().await;
	assert!(sizes.len() == 3 && sizes[2] > 2 * HEAVY, "{sizes:?}");
	assert_eq!(fetch_sizes(first, 1, 2).await, [16, HEAVY]);
	assert_eq!(sent().await, sizes, "the relay holds the group");
}

/// A subscription reads groups whole, so the slice a relay holds of one never answers it.
#[kio::test]
async fn a_subscription_reads_past_a_relays_slice() {
	let fanned = fanned("moq-lite-07", "moq-lite-07", 0, 2).await;
	for _ in 0..2 {
		write_heavy(&fanned.track);
	}
	assert_eq!(fetch_sizes(&fanned.viewers[0], 0, 1).await, [16]);
	let ranges = track::Subscription::default().with_ranges([support::keys(0..=1)]);
	let mut reader = fanned.viewers[1]
		.track("video")
		.unwrap()
		.subscribe(ranges)
		.await
		.unwrap();
	for _ in 0..2 {
		let mut group = kio::clock::timeout(Duration::from_secs(5), reader.recv_group())
			.await
			.expect("a group arrives")
			.unwrap()
			.unwrap();
		let mut frames = 0;
		while group.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
		assert_eq!(
			(frames, group.end()),
			(3, Some(group.start + 1)),
			"group {}",
			group.start
		);
	}
}

/// A limited fetch of a group yet to be produced waits for it, as a whole one does.
#[kio::test]
async fn a_limited_fetch_waits_for_its_group() {
	let fanned = fanned("moq-lite-07", "moq-lite-07", 0, 1).await;
	write_heavy(&fanned.track);
	let remote = fanned.viewers[0].clone();
	let fetching = kio::clock::sim::spawn(async move { fetch_sizes(&remote, 1, 1).await });
	kio::clock::sleep(Duration::from_secs(1)).await;
	write_heavy(&fanned.track);
	assert_eq!(fetching.await.unwrap(), [16]);
}

/// A wire that asks for no part of a group brings all of it, and the reader still stops at its limit.
#[kio::test]
async fn an_older_wire_limits_the_reader_alone() {
	for (up, down) in [
		("moq-lite-05", "moq-lite-07"),
		("moq-lite-06", "moq-lite-07"),
		("moq-transport-22", "moq-lite-07"),
		("moq-lite-07", "moq-lite-05"),
		("moq-lite-07", "moq-lite-06"),
		("moq-lite-07", "moq-transport-22"),
	] {
		let fanned = fanned(up, down, 0, 1).await;
		for _ in 0..2 {
			write_heavy(&fanned.track);
		}
		assert_eq!(fetch_sizes(&fanned.viewers[0], 0, 1).await, [16], "{up} to {down}");
		let whole = fetch_sizes(&fanned.viewers[0], 0, None).await;
		assert_eq!(whole, [16, HEAVY, HEAVY], "{up} to {down}");
	}
}
