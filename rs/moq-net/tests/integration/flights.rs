#![cfg(feature = "async")]

//! A late joiner of a live group far past its 32 MiB tail replays it from frame 0 through
//! a flight: each relay in the chain asks the hop above for the group from the frame it
//! shed, and the origin's handler serves it. The joiner hands over to the live copy once it
//! catches up, and every flight in the chain then stops.

use crate::WithMax as _;
use moq_net::frame::Frame;
use std::sync::{
	Arc, LazyLock,
	atomic::{AtomicU64, Ordering},
};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use moq_net::{Version, cache, frame, group, origin, track};

use crate::support::AppendNext;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

/// 48 MiB of 16 KiB frames: half again the live tail.
const FRAMES: u32 = 3_000;

const VERSIONS: &[&str] = &["moq-lite-07"];

/// Frame `index`: 16 KiB naming its index.
fn numbered(index: u32) -> Bytes {
	Bytes::from(index.to_le_bytes().repeat(4096))
}

fn number(frame: &frame::Frame) -> u32 {
	u32::from_le_bytes(frame.payload[..4].try_into().unwrap())
}

/// The header admission weighs: only its size.
fn info(payload: &Bytes) -> frame::Info {
	frame::Info {
		size: payload.len() as u64,
		timestamp: moq_net::Timestamp::unscaled(0),
	}
}

fn origin(hop: u64, pool: &cache::Pool) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.pool = pool.clone();
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// Write `payload` once `group`'s fastest reader leaves room, or return `false` once no
/// reader waits on it: its fill gave it up and nobody reads it. Without a payload, the
/// archive has nothing newer yet, so only wait for that.
async fn write_paced(
	group: &mut group::Producer,
	fill: &track::FillGroups,
	demand: &mut group::Demand,
	payload: Option<Bytes>,
) -> bool {
	let key = group.start;
	let room = kio::wait(|waiter| {
		while let Poll::Ready(Ok(_)) = demand.poll_wanted_changed(waiter) {}
		if fill.poll_unwanted(key, waiter).is_ready() && !demand.wanted() {
			return Poll::Ready(false);
		}
		match &payload {
			Some(payload) => group.poll_ready(waiter, &info(payload)).map(|()| true),
			None => Poll::Pending,
		}
	})
	.await;
	room && payload.is_some_and(|payload| {
		group
			.write_frame(Frame::new(moq_net::Timestamp::unscaled(group.start), payload))
			.is_ok()
	})
}

/// The origin's handler: serves each fill from the frame it starts at, paced by its riders,
/// counting the frames it writes and the fills it ends. With `finish`, the archive holds the
/// whole group, so each fill finishes after its last frame.
fn serve(
	requests: track::Requests,
	written: Arc<AtomicU64>,
	ended: Arc<AtomicU64>,
	finish: bool,
	payload: fn(u32) -> Bytes,
) {
	drop(kio::clock::sim::spawn(async move {
		while let Ok(Some(fill)) = requests.requested_fill().await {
			let start = fill.start();
			let mut group = fill.accept(start.group, None).expect("accept").expect("a fresh group");
			let mut demand = group.demand();
			let (written, ended) = (written.clone(), ended.clone());
			drop(kio::clock::sim::spawn(async move {
				for index in start.frame as u32.. {
					let payload = (index < FRAMES).then(|| payload(index));
					if payload.is_none() && finish {
						group.finish().expect("finish");
						break;
					}
					if !write_paced(&mut group, &fill, &mut demand, payload).await {
						break;
					}
					written.fetch_add(1, Ordering::Relaxed);
				}
				ended.fetch_add(1, Ordering::Relaxed);
			}));
		}
	}));
}

/// Read the next frame of `group`, failing on anything else.
async fn next(group: &mut group::Consumer, version: &str, index: u32) -> u32 {
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.unwrap_or_else(|_| panic!("{version}: frame {index} never arrived"))
		.unwrap_or_else(|err| panic!("{version}: frame {index}: {err}"))
		.unwrap_or_else(|| panic!("{version}: the group ended before frame {index}"));
	number(&frame)
}

/// Whether `group` ends cleanly at its next read.
async fn next_end(group: &mut group::Consumer, version: &str) -> bool {
	kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.unwrap_or_else(|_| panic!("{version}: the group never ended"))
		.unwrap_or_else(|err| panic!("{version}: the end: {err}"))
		.is_none()
}

#[kio::test]
async fn a_late_joiner_replays_through_a_relay_chain() {
	for version in VERSIONS {
		chain(version, Replay::Live).await;
	}
}

/// A moq-transport hop refuses a FETCH reaching past the live edge of a live group, as a
/// flight's whole-group FETCH does, before reading any of it: the late joiner is refused
/// rather than replayed, and no flight reaches the origin.
#[kio::test]
async fn moq_transport_refuses_a_replay_of_a_live_group() {
	chain("moq-transport-22", Replay::Refused).await;
}

/// A moq-transport hop answers a FETCH of a finished group before reading it, then streams
/// its objects, so a group far past one tail replays through each hop's flight.
#[kio::test]
async fn moq_transport_replays_a_finished_group() {
	chain("moq-transport-22", Replay::Finished).await;
}

/// A moq-transport relay holding none of a finished group, far past its ingest window,
/// answers a FETCH of it once its own copy finishes arriving, which nothing reads until
/// FETCH_OK, then streams it, riding a flight for the front its copy shed.
#[kio::test]
async fn moq_transport_relays_a_cold_finished_group() {
	let version = "moq-transport-22";
	let version_parsed: Version = version.parse().unwrap();
	let pools: [cache::Pool; 3] = Default::default();
	let publisher = origin(1, &pools[0]);
	let upper = origin(2, &pools[1]);
	let lower = origin(3, &pools[2]);

	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let track = route.broadcast().create_track("data", track::Info::default()).unwrap();
	route.announce().unwrap();
	let (written, ended) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
	serve(track.requests(), written, ended, true, numbered);
	let mut group = track.append_next(numbered(0)).unwrap();
	for index in 1..FRAMES {
		group
			.write_frame(Frame::new(moq_net::Timestamp::unscaled(group.start), numbered(index)))
			.unwrap();
	}
	group.finish().unwrap();

	let mut options = MockConnectOptions::new(version_parsed);
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(upper.clone());
	let _upper_link = connect_mock(options).await;
	let mut options = MockConnectOptions::new(version_parsed);
	options.server_publish = Some(upper.consume());
	options.client_subscribe = Some(lower.clone());
	let _lower_link = connect_mock(options).await;

	let remote = kio::clock::timeout(TIMEOUT, lower.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.expect("an identity");
	let mut fetched = kio::clock::timeout(TIMEOUT, remote.track("data").unwrap().fetch_group(0, None))
		.await
		.expect("fetch timeout")
		.expect("fetch");
	for index in 0..FRAMES {
		assert_eq!(next(&mut fetched, version, index).await, index, "{version}: fetched");
	}
	assert!(
		next_end(&mut fetched, version).await,
		"{version}: the fetch ends with the group"
	);
}

/// Wires that cannot signal compression, so the relay inflates for them.
const LEGACY: &[&str] = &["moq-lite-06", "moq-lite-03"];

/// The compressed relay's cache, far below one group's 32 MiB tail.
const SMALL_POOL: u64 = 4 << 20;

/// Frame `index` of a compressed group: 12 KiB of noise only it holds, then 4 KiB repeating
/// the frame before it. Both the stored and the plain group pass the 32 MiB tail, and a frame
/// inflated without the one before it comes out wrong.
fn chained(index: u32) -> Bytes {
	static GROUP: LazyLock<Vec<Bytes>> = LazyLock::new(|| {
		let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
		let mut frames: Vec<Bytes> = Vec::with_capacity(FRAMES as usize);
		for _ in 0..FRAMES {
			let mut frame = Vec::with_capacity(16 << 10);
			while frame.len() < 12 << 10 {
				state ^= state << 13;
				state ^= state >> 7;
				state ^= state << 17;
				frame.extend_from_slice(&state.to_le_bytes());
			}
			match frames.last() {
				Some(before) => frame.extend_from_slice(&before[..4 << 10]),
				None => frame.resize(16 << 10, 0),
			}
			frames.push(Bytes::from(frame));
		}
		frames
	});
	GROUP[index as usize].clone()
}

/// Read frame `index` of a [`chained`] group.
async fn next_chained(group: &mut group::Consumer, version: &str, index: u32) {
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.unwrap_or_else(|_| panic!("{version}: frame {index} never arrived"))
		.unwrap_or_else(|err| panic!("{version}: frame {index}: {err}"))
		.unwrap_or_else(|| panic!("{version}: the group ended before frame {index}"));
	assert!(frame.payload == chained(index), "{version}: frame {index} differs");
}

/// Group 0 of `live/data`, read by a new origin over `version` from `relay`.
async fn legacy_reader(relay: &origin::Producer, hop: u64, version: &str) -> LegacyReader {
	let origin = origin(hop, &cache::Pool::default());
	let mut options = MockConnectOptions::new(version.parse().unwrap());
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(origin.clone());
	let link = connect_mock(options).await;
	let remote = kio::clock::timeout(TIMEOUT, origin.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.expect("an identity");
	let subscriber = kio::clock::timeout(
		TIMEOUT,
		remote.track("data").unwrap().subscribe(track::Subscription::default()),
	)
	.await
	.expect("subscribe timeout")
	.expect("subscribe");
	assert_eq!(subscriber.info().compression, track::Compression::None, "{version}");
	LegacyReader {
		subscriber,
		_link: link,
		_origin: origin,
	}
}

struct LegacyReader {
	subscriber: track::Subscriber,
	_link: MockPair,
	_origin: origin::Producer,
}

impl LegacyReader {
	async fn group(&mut self) -> group::Consumer {
		kio::clock::timeout(TIMEOUT, self.subscriber.recv_group())
			.await
			.expect("group timeout")
			.unwrap()
			.expect("group 0")
	}
}

/// A compressed group far past its tail crosses a relay whose whole cache is a fraction of
/// that tail to readers that cannot take DEFLATE: one that keeps up reads every frame, and a
/// late one replays the group from frame 0, inflated from a flight's own copy.
#[kio::test]
#[cfg_attr(miri, ignore = "moves a 48 MiB group through a relay")]
async fn a_long_compressed_group_reaches_legacy_readers_through_a_small_cache() {
	for version in LEGACY {
		let publisher = origin(1, &cache::Pool::default());
		let pool = cache::Pool::new(cache::Config::default().with_capacity(SMALL_POOL));
		let relay = origin(2, &pool);

		let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let compressed = track::Info::default().with_compression(track::Compression::Deflate);
		let track = route.broadcast().create_track("data", compressed).unwrap();
		route.announce().unwrap();
		let (written, ended) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
		serve(track.requests(), written.clone(), ended.clone(), false, chained);

		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(relay.clone());
		let _upstream = connect_mock(options).await;

		let mut keeping_up = legacy_reader(&relay, 3, version).await;
		let mut live = track.append_next(chained(0)).unwrap();
		let mut reader = keeping_up.group().await;
		next_chained(&mut reader, version, 0).await;
		let mut held = 0;
		for index in 1..FRAMES {
			let payload = chained(index);
			kio::wait(|waiter| live.poll_ready(waiter, &info(&payload))).await;
			live.write_frame(Frame::new(moq_net::Timestamp::unscaled(live.start), payload))
				.unwrap();
			next_chained(&mut reader, version, index).await;
			held = pool.used().max(held);
		}
		assert!(held < 2 * SMALL_POOL, "{version}: the live group held {held} bytes");
		assert_eq!(
			written.load(Ordering::Relaxed),
			0,
			"{version}: keeping up needs no flight"
		);

		let mut late = legacy_reader(&relay, 4, version).await;
		let mut replay = late.group().await;
		let mut held = 0;
		for index in 0..FRAMES {
			next_chained(&mut replay, version, index).await;
			held = pool.used().max(held);
		}
		assert!(held < 2 * SMALL_POOL, "{version}: the replay held {held} bytes");

		// Both readers, the late one back on the live copy, follow the group to its end.
		live.finish().unwrap();
		assert!(next_end(&mut reader, version).await, "{version}: the live reader's end");
		assert!(next_end(&mut replay, version).await, "{version}: the replay's end");

		let fetched = written.load(Ordering::Relaxed);
		assert!(
			(1..u64::from(FRAMES)).contains(&fetched),
			"{version}: the origin wrote {fetched} frames"
		);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(ended.load(Ordering::Relaxed), 1, "{version}: one flight, stopped");
	}
}

/// What a late joiner of group 0 finds at the bottom of the chain.
#[derive(Clone, Copy, PartialEq)]
enum Replay {
	/// The live group, replayed from frame 0 until the joiner hands over to the live copy.
	Live,
	/// The finished group, replayed from frame 0 to its end.
	Finished,
	/// A refusal.
	Refused,
}

/// Join group 0 late at the bottom of a two-relay chain, expecting `replay`.
async fn chain(version: &str, replay: Replay) {
	let version_parsed: Version = version.parse().unwrap();
	let pools: [cache::Pool; 3] = Default::default();
	let publisher = origin(1, &pools[0]);
	let upper = origin(2, &pools[1]);
	let lower = origin(3, &pools[2]);

	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let track = route.broadcast().create_track("data", track::Info::default()).unwrap();
	route.announce().unwrap();
	let (written, ended) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
	serve(
		track.requests(),
		written.clone(),
		ended.clone(),
		replay == Replay::Finished,
		numbered,
	);

	let mut options = MockConnectOptions::new(version_parsed);
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(upper.clone());
	let _upper_link = connect_mock(options).await;
	let mut options = MockConnectOptions::new(version_parsed);
	options.server_publish = Some(upper.consume());
	options.client_subscribe = Some(lower.clone());
	let _lower_link = connect_mock(options).await;

	let remote = kio::clock::timeout(TIMEOUT, lower.consume().follow("live", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.expect("an identity");
	let subscription = || {
		track::Subscription::default()
			.with_ranges([crate::support::keys(0..)])
			.with_max(Duration::from_secs(3600))
	};
	let mut live_sub = kio::clock::timeout(TIMEOUT, remote.track("data").unwrap().subscribe(subscription()))
		.await
		.expect("subscribe timeout")
		.expect("subscribe");

	// The live reader at the bottom of the chain keeps up with the publisher.
	let mut live = track.append_next(numbered(0)).unwrap();
	let mut reader = kio::clock::timeout(TIMEOUT, live_sub.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.expect("group 0");
	assert_eq!(next(&mut reader, version, 0).await, 0);
	for index in 1..FRAMES {
		kio::wait(|waiter| live.poll_ready(waiter, &info(&numbered(index)))).await;
		live.write_frame(Frame::new(moq_net::Timestamp::unscaled(live.start), numbered(index)))
			.unwrap();
		assert_eq!(next(&mut reader, version, index).await, index, "{version}: live");
	}

	if replay == Replay::Finished {
		live.finish().unwrap();
		assert!(
			next_end(&mut reader, version).await,
			"{version}: the live reader sees the end"
		);
	}

	// A late joiner at the bottom: every copy in the chain shed frame 0.
	let mut late_sub = kio::clock::timeout(TIMEOUT, remote.track("data").unwrap().subscribe(subscription()))
		.await
		.expect("subscribe timeout")
		.expect("subscribe");
	let mut late = kio::clock::timeout(TIMEOUT, late_sub.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.expect("group 0");
	if replay == Replay::Refused {
		let refused = kio::clock::timeout(TIMEOUT, late.read_frame())
			.await
			.unwrap_or_else(|_| panic!("{version}: never answered"));
		assert!(refused.is_err(), "{version}: {refused:?}");
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(written.load(Ordering::Relaxed), 0, "{version}: no flight at the origin");
		return;
	}
	let mut held = 0;
	for index in 0..FRAMES {
		assert_eq!(next(&mut late, version, index).await, index, "{version}: replayed");
		held = pools.iter().map(cache::Pool::used).max().unwrap().max(held);
	}

	if replay == Replay::Finished {
		assert!(
			next_end(&mut late, version).await,
			"{version}: the replay ends with the group"
		);
	}

	// The joiner left its flight for the live copy before the flights fetched the whole
	// group, and every flight in the chain stopped. A finished group is short enough that
	// its flight, a window ahead of the handover, reaches its end.
	let fetched = written.load(Ordering::Relaxed);
	assert!(
		replay == Replay::Finished || fetched < u64::from(FRAMES),
		"{version}: the origin wrote {fetched} frames"
	);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(ended.load(Ordering::Relaxed), 1, "{version}: one flight, stopped");
	// A live copy and one flight per hop, each held to its 32 MiB tail.
	assert!(held < 80 << 20, "{version}: a hop held {} MiB", held >> 20);
}
