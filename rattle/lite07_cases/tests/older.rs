//! A relay in Rattle between endpoints of the `moq-net` that ships, of which at least one speaks moq-lite-01 to -06.

// Miri would run all of `moq-net` too, which takes it hours. It has `pinned.rs`.
#![cfg(not(miri))]

mod relay;

use std::time::Duration;

use lite07_cases::Op;
use moq_net::{
	Session, Timescale, Timestamp, broadcast,
	frame::Frame,
	goaway::Goaway,
	origin::{self, RouteOptions},
	track::{self, Compression, Info, Range, Start, Subscription},
};
use relay::{Relay, dial, link, negotiate, origin, soon};

/// Every version but the last, which the others meet too.
const OLDER: std::ops::RangeInclusive<u64> = 1..=6;

/// Keys that only count, as all of these versions have them.
fn counted() -> Info {
	Info::default().with_timescale(None).with_max_age(None)
}

fn write(track: &track::Producer, key: u64) {
	let ts = Timestamp::unscaled(key);
	let mut group = track.append_group(Frame::new(ts, format!("{key}a"))).unwrap();
	group.write_frame(Frame::new(ts, format!("{key}b"))).unwrap();
	group.finish_at(key + 1).unwrap();
}

/// The next group's key and all that is in it.
async fn read(what: &str, sub: &mut track::Subscriber) -> Option<(u64, Vec<String>)> {
	let mut group = soon(what, sub.recv_group()).await.unwrap()?;
	let mut frames = Vec::new();
	while let Some(frame) = soon(what, group.read_frame()).await.unwrap() {
		frames.push(String::from_utf8(frame.payload.to_vec()).unwrap());
	}
	Some((group.start, frames))
}

/// The keys of the next groups, in order, each of which has to be whole.
async fn read_keys(what: &str, sub: &mut track::Subscriber, count: usize) -> Vec<u64> {
	let mut keys = Vec::new();
	for _ in 0..count {
		let Some((key, frames)) = read(what, sub).await else { break };
		assert_eq!(frames, [format!("{key}a"), format!("{key}b")], "{what}");
		keys.push(key);
	}
	keys.sort();
	keys
}

fn whole(key: u64) -> Option<(u64, Vec<String>)> {
	Some((key, vec![format!("{key}a"), format!("{key}b")]))
}

fn range(range: Range) -> Subscription {
	Subscription::default().with_ranges([range])
}

fn live() -> Subscription {
	range(Range::from(Start::LATEST))
}

/// The groups with these keys.
fn keys(start: u64, end: Option<u64>) -> Range {
	let mut range = Range::from(Start::Time(start));
	range.end = end.map(|end| end - 1);
	range
}

/// A publisher, relays, and a subscriber that has the broadcast.
struct Chain {
	_publisher: origin::Producer,
	route: Option<origin::Route>,
	relays: Vec<Relay>,
	near: (Session, u64),
	far: (Session, u64),
	subscriber: origin::Producer,
	remote: broadcast::Consumer,
	name: String,
}

impl Chain {
	/// Every session has a version, the publisher's first. `make` has the tracks before anybody comes.
	async fn new(versions: &[u64], make: impl FnOnce(&origin::Route)) -> Self {
		let name = format!("{versions:?}");
		let (publisher, subscriber) = (origin(), origin());
		let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
		make(&route);
		route.announce().unwrap();
		let relays: Vec<_> = (1..versions.len() as u64).map(Relay::new).collect();
		for (pair, version) in relays.windows(2).zip(&versions[1..]) {
			link(&pair[0], &pair[1], *version);
		}
		let near = dial(&relays[0], versions[0], Some(&publisher), None).await;
		let far = dial(relays.last().unwrap(), *versions.last().unwrap(), None, Some(&subscriber)).await;
		let remote = follow(&name, &subscriber).await;
		Self { _publisher: publisher, route: Some(route), relays, near, far, subscriber, remote, name }
	}

	async fn subscribe(&self, subscription: Subscription) -> track::Subscriber {
		let track = self.remote.track("video").unwrap();
		soon(&self.name, track.subscribe(subscription)).await.unwrap()
	}

	fn close(self) {
		for relay in &self.relays {
			relay.close();
		}
	}
}

async fn follow(what: &str, subscriber: &origin::Producer) -> broadcast::Consumer {
	let mut follow = subscriber.consume().follow("cam", None).unwrap();
	soon(what, follow.available()).await.unwrap().unwrap()
}

/// A chain whose publisher wrote so many groups already.
async fn chain(versions: &[u64], info: Info, count: u64) -> (Chain, track::Producer) {
	let mut made = None;
	let chain = Chain::new(versions, |route| {
		let track = route.broadcast().create_track("video", info).unwrap();
		for key in 0..count {
			write(&track, key);
		}
		made = Some(track);
	})
	.await;
	(chain, made.unwrap())
}

/// A track goes on, and ends, from any version to any other.
#[kio::test]
async fn a_live_track_goes_from_any_version_to_any() {
	for near in 1..=7 {
		for far in 1..=7 {
			let (chain, track) = chain(&[near, far], counted(), 1).await;
			let mut sub = chain.subscribe(live()).await;
			assert_eq!(read(&chain.name, &mut sub).await, whole(0), "{}", chain.name);
			for key in 1..4 {
				write(&track, key);
				assert_eq!(read(&chain.name, &mut sub).await, whole(key), "{}", chain.name);
			}
			let end = track.finish().unwrap();
			assert_eq!(read(&chain.name, &mut sub).await, None, "{}", chain.name);
			drop(end);
			chain.close();
		}
	}
}

/// Without a transport that says so, both sides agree on the version that the client likes best, and go on with that.
#[kio::test]
async fn versions_are_agreed_on() {
	let (chain, track) = chain(&[7, 7], counted(), 1).await;
	for (theirs, ours, expected) in [
		(&[7, 6, 2, 1][..], &[1, 2, 3, 4, 5, 6, 7][..], "moq-lite-07"),
		(&[3, 7][..], &[7, 3][..], "moq-lite-03"),
		(&[7, 5, 2][..], &[2, 5][..], "moq-lite-05"),
		(&[6, 4, 2, 1][..], &[1, 2][..], "moq-lite-02"),
		(&[1][..], &[2, 1][..], "moq-lite-01"),
	] {
		let subscriber = origin();
		let (session, id) = negotiate(&chain.relays[0], theirs, ours, &subscriber).await;
		assert_eq!(session.version().to_string(), expected);
		let remote = follow(expected, &subscriber).await;
		let mut sub = soon(expected, remote.track("video").unwrap().subscribe(live())).await.unwrap();
		assert_eq!(read(expected, &mut sub).await, whole(0), "{expected}");
		assert!(chain.relays[0].is_open(id));
	}
	drop(track);
	chain.close();
}

/// Relays that meet on an older version pass it on all the same.
#[kio::test]
async fn relays_meet_on_any_version() {
	for version in OLDER {
		let (chain, track) = chain(&[7, version, version, 7], counted(), 1).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(0));
		for key in 1..4 {
			write(&track, key);
			assert_eq!(read(&chain.name, &mut sub).await, whole(key), "{}", chain.name);
		}
		chain.close();
	}
}

/// A frame is passed on as it comes, not once its group is whole.
#[kio::test]
async fn a_group_goes_through_frame_by_frame() {
	for version in OLDER {
		let (chain, track) = chain(&[version, version], counted(), 0).await;
		let mut sub = chain.subscribe(live()).await;
		let ts = Timestamp::unscaled(0);
		let mut group = track.append_group(Frame::new(ts, "0")).unwrap();
		let mut got = soon(&chain.name, sub.recv_group()).await.unwrap().unwrap();
		for index in 0..10u64 {
			let frame = soon(&chain.name, got.read_frame()).await.unwrap().unwrap();
			assert_eq!(frame.payload, index.to_string());
			if index < 9 {
				group.write_frame(Frame::new(ts, (index + 1).to_string())).unwrap();
			}
		}
		group.finish_at(1).unwrap();
		assert!(soon(&chain.name, got.read_frame()).await.unwrap().is_none());
		chain.close();
	}
}

/// A moq-lite-07 publisher that doesn't know yet how far its group reaches just ends the stream, as each catalog does. So does
/// whoever passes that on, as a reset may take the group back. One that was given up is never passed on as if it were whole.
#[kio::test]
async fn a_group_ends_as_its_publisher_ended_it() {
	for version in 1..=7 {
		let (chain, track) = chain(&[7, version], counted(), 0).await;
		let mut sub = chain.subscribe(live()).await;
		for key in 0..4 {
			let is_closed = key % 2 == 0;
			let ts = Timestamp::unscaled(key);
			let mut group = track.append_group(Frame::new(ts, "a")).unwrap();
			group.write_frame(Frame::new(ts, "b")).unwrap();
			let mut given_up = None;
			if is_closed {
				#[expect(deprecated, reason = "it doesn't say the end, which is the point")]
				group.finish().unwrap();
			} else {
				given_up = Some(group);
			}
			let what = format!("{} at {key}", chain.name);
			let mut got = soon(&what, sub.recv_group()).await.unwrap().unwrap();
			assert_eq!(got.start, key, "{what}");
			for frame in ["a", "b"] {
				assert_eq!(soon(&what, got.read_frame()).await.unwrap().unwrap().payload, frame, "{what}");
			}
			drop(given_up);
			let end = soon(&what, got.read_frame()).await;
			assert_eq!(end.is_ok_and(|frame| frame.is_none()), is_closed, "{what}");
		}
		chain.close();
	}
}

#[kio::test]
async fn a_large_frame_goes_through() {
	for version in OLDER {
		let (chain, track) = chain(&[version, version], counted(), 0).await;
		let mut sub = chain.subscribe(live()).await;
		let large: Vec<u8> = (0..1_000_000u32).map(|it| (it.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
		track.append_group(Frame::new(Timestamp::unscaled(0), large.clone())).unwrap().finish_at(1).unwrap();
		let mut group = soon(&chain.name, sub.recv_group()).await.unwrap().unwrap();
		assert!(soon(&chain.name, group.read_frame()).await.unwrap().unwrap().payload == large);
		chain.close();
	}
}

/// What a relay fetches from a publisher that serves one group at a time.
#[kio::test]
async fn a_subscriber_looks_back() {
	// Only a relay asks another one so: moq-net answers, but never asks.
	for versions in [&[5, 7][..], &[6, 7], &[7, 5, 7], &[7, 6, 7]] {
		let (chain, track) = chain(versions, counted(), 5).await;
		let mut sub = chain.subscribe(range(Range::from(Start::Oldest))).await;
		assert_eq!(read_keys(&chain.name, &mut sub, 5).await, [0, 1, 2, 3, 4], "{}", chain.name);
		write(&track, 5);
		assert_eq!(read(&chain.name, &mut sub).await, whole(5));
		let mut sub = chain.subscribe(range(keys(1, Some(4)))).await;
		assert_eq!(read_keys(&chain.name, &mut sub, 4).await, [1, 2, 3], "{}", chain.name);
		chain.close();
	}
}

/// These versions send the latest groups first, so a relay can't hold all that come before the one that is next.
#[kio::test]
async fn a_long_history_comes_in_parts() {
	for versions in [&[5, 7][..], &[6, 7], &[7, 5, 7], &[7, 6, 7]] {
		let (chain, _track) = chain(versions, counted(), 1000).await;
		let mut sub = chain.subscribe(range(keys(0, Some(1000)))).await;
		let all: Vec<_> = (0..1000).collect();
		assert_eq!(read_keys(&chain.name, &mut sub, 1000).await, all, "{}", chain.name);
		// A client asks again for what it was told doesn't come, which here is nothing, so it has each of them once.
		let (_, sent) = chain.relays.last().unwrap().bytes(chain.far.1);
		assert!(sent < 25_000, "{}: {sent}", chain.name);
		chain.close();
	}
}

/// How far back a subscriber wants is a matter of time to moq-lite-06 too.
#[kio::test]
async fn a_subscriber_looks_back_by_age() {
	for versions in [&[6, 7][..], &[7, 6, 7]] {
		let (chain, track) = chain(versions, counted(), 5).await;
		let back = Start::Live { min: Some(Duration::from_secs(10)), max: Some(Duration::from_secs(10)) };
		let mut sub = chain.subscribe(range(Range::from(back))).await;
		assert_eq!(read_keys(&chain.name, &mut sub, 5).await, [0, 1, 2, 3, 4], "{}", chain.name);
		write(&track, 5);
		assert_eq!(read(&chain.name, &mut sub).await, whole(5));
		chain.close();
	}
}

/// Keys can be far apart, and a relay asks for no more than what is there.
#[kio::test]
async fn a_sparse_track_is_cheap_to_look_back_in() {
	for versions in [&[5, 7][..], &[6, 7], &[7, 5, 7], &[7, 6, 7]] {
		let (chain, track) = chain(versions, counted(), 0).await;
		for key in [0, 40_000, 90_000, 2_000_000_000] {
			write(&track, key);
		}
		let mut sub = chain.subscribe(range(keys(1, Some(1_000_000_000)))).await;
		assert_eq!(read_keys(&chain.name, &mut sub, 3).await, [40_000, 90_000], "{}", chain.name);
		let (from, to) = chain.relays[0].bytes(chain.near.1);
		assert!(from + to < 2000, "{}: {from} and {to}", chain.name);
		chain.close();
	}
}

/// Below moq-lite-05 there is nothing to fetch with, so a subscriber is told that those groups don't come, and goes on.
#[kio::test]
async fn what_cannot_be_fetched_is_left_out() {
	for version in 1..=4 {
		let (chain, track) = chain(&[version, 7], counted(), 5).await;
		let mut sub = chain.subscribe(range(Range::from(Start::Oldest))).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(4), "{}", chain.name);
		write(&track, 5);
		assert_eq!(read(&chain.name, &mut sub).await, whole(5), "{}", chain.name);
		chain.close();
	}
}

/// A subscriber of an older version says where it starts, and since moq-lite-03 it gets all from there.
#[kio::test]
async fn an_explicit_start_holds() {
	for version in 3..=6 {
		let (chain, track) = chain(&[7, version], counted(), 5).await;
		let mut sub = chain.subscribe(range(keys(2, None))).await;
		assert_eq!(read_keys(&chain.name, &mut sub, 3).await, [2, 3, 4], "{}", chain.name);
		write(&track, 5);
		assert_eq!(read(&chain.name, &mut sub).await, whole(5));
		chain.close();
	}
}

#[kio::test]
async fn a_bounded_range_ends() {
	for version in 3..=6 {
		let (chain, _track) = chain(&[7, version], counted(), 5).await;
		let mut sub = chain.subscribe(range(keys(1, Some(4)))).await;
		assert_eq!(read_keys(&chain.name, &mut sub, 4).await, [1, 2, 3], "{}", chain.name);
		chain.close();
	}
}

/// A subscription that changes gets no group twice.
#[kio::test]
async fn a_subscription_changes() {
	for version in 3..=6 {
		let (chain, track) = chain(&[version, version], counted(), 3).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(2));
		for key in 3..6 {
			let start = Start::Live { min: Some(Duration::ZERO), max: Some(Duration::from_secs(key)) };
			sub.update(range(Range::from(start).with_priority(key as i8))).unwrap();
			kio::clock::sleep(Duration::from_millis(50)).await;
			write(&track, key);
			assert_eq!(read(&chain.name, &mut sub).await, whole(key), "{}", chain.name);
		}
		chain.close();
	}
}

/// The versions that describe a track do so, and none of them makes its keys times.
#[kio::test]
async fn a_track_is_described() {
	for near in 5..=7 {
		for far in 5..=7 {
			let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(Duration::from_secs(7)).with_priority(3);
			let (chain, _track) = chain(&[near, far], info, 0).await;
			let got = soon(&chain.name, chain.remote.track("video").unwrap().info()).await.unwrap();
			assert_eq!((got.priority, got.max_age), (3, Some(Duration::from_secs(7))), "{}", chain.name);
			let is_timed = near == 7 && far == 7;
			assert_eq!(got.timescale, if is_timed { Some(Timescale::MILLI) } else { None }, "{}", chain.name);
			assert!(soon(&chain.name, chain.remote.track("audio").unwrap().info()).await.is_err());
			chain.close();
		}
	}
}

/// A track that isn't there is refused by any version.
#[kio::test]
async fn an_unknown_track_is_refused() {
	for near in 1..=7 {
		for far in 1..=6 {
			let (chain, _track) = chain(&[near, far], counted(), 1).await;
			let track = chain.remote.track("audio").unwrap();
			let refused = soon(&chain.name, async {
				match track.subscribe(live()).await {
					Ok(mut sub) => sub.recv_group().await.is_err(),
					Err(_) => true,
				}
			});
			assert!(refused.await, "{}", chain.name);
			assert!(chain.relays[0].is_open(chain.near.1) && chain.relays[0].is_open(chain.far.1), "{}", chain.name);
			chain.close();
		}
	}
}

/// No older version has compression, so its subscribers get what was compressed as it was before.
#[kio::test]
async fn a_compressed_track_is_inflated() {
	for version in OLDER {
		let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None).with_compression(Compression::Deflate);
		let (chain, track) = chain(&[7, version], info, 0).await;
		let mut sub = chain.subscribe(live()).await;
		let ts = |ms| Timestamp::from_millis(ms).unwrap();
		let frames = ["all alike ".repeat(20_000), String::new(), "all alike ".repeat(2000), "z".into()];
		for key in [0, 100] {
			let mut group = track.append_group(Frame::new(ts(key), frames[0].clone())).unwrap();
			for frame in &frames[1..] {
				group.write_frame(Frame::new(ts(key + 5), frame.clone())).unwrap();
			}
			group.finish_at(key + 100).unwrap();
			let mut got = soon(&chain.name, sub.recv_group()).await.unwrap().unwrap();
			assert_eq!(got.start, key);
			for frame in &frames {
				assert!(soon(&chain.name, got.read_frame()).await.unwrap().unwrap().payload == *frame, "{}", chain.name);
			}
			assert!(soon(&chain.name, got.read_frame()).await.unwrap().is_none());
		}
		let (from, _) = chain.relays[0].bytes(chain.near.1);
		assert!(from < 5000, "{from}");
		chain.close();
	}
}

/// A broadcast ends, and another one takes its name.
#[kio::test]
async fn a_broadcast_ends_and_another_comes() {
	for version in OLDER {
		let (mut chain, track) = chain(&[version, version, version], counted(), 1).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(0));
		drop((track.finish().unwrap(), sub, chain.route.take()));
		soon(&chain.name, chain.remote.closed()).await;

		let route = chain._publisher.route("cam", RouteOptions::hidden()).unwrap();
		let track = route.broadcast().create_track("video", counted()).unwrap();
		write(&track, 7);
		route.announce().unwrap();
		chain.remote = follow(&chain.name, &chain.subscriber).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(7), "{}", chain.name);
		chain.close();
	}
}

/// The publisher's session goes, and comes back.
#[kio::test]
async fn a_publisher_goes() {
	for version in OLDER {
		let (chain, track) = chain(&[version, version], counted(), 1).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(0));
		chain.relays[0].cut(chain.near.1);
		kio::clock::sleep(Duration::from_secs(5)).await;
		assert!(chain.relays[0].is_open(chain.far.1), "{}", chain.name);
		drop(sub);

		let _again = dial(&chain.relays[0], version, Some(&chain._publisher), None).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		let remote = follow(&chain.name, &chain.subscriber).await;
		let mut sub = soon(&chain.name, remote.track("video").unwrap().subscribe(live())).await.unwrap();
		write(&track, 1);
		let got = read_keys(&chain.name, &mut sub, 1).await;
		assert!(got == [0] || got == [1], "{}: {got:?}", chain.name);
		chain.close();
	}
}

/// Relays in a ring don't bring a broadcast back to where it came from.
#[kio::test]
async fn a_ring_has_no_loop() {
	for version in 4..=6 {
		let what = format!("moq-lite-{version:02}");
		let (publisher, subscriber) = (origin(), origin());
		let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
		let track = route.broadcast().create_track("video", counted()).unwrap();
		route.announce().unwrap();
		let relays = [1, 2, 3].map(Relay::new);
		for (one, other) in [(0, 1), (1, 2), (2, 0)] {
			link(&relays[one], &relays[other], version);
		}
		let _near = dial(&relays[0], version, Some(&publisher), None).await;
		let _far = dial(&relays[2], version, None, Some(&subscriber)).await;
		let remote = follow(&what, &subscriber).await;
		let mut sub = soon(&what, remote.track("video").unwrap().subscribe(live())).await.unwrap();
		for key in 0..3 {
			write(&track, key);
			assert_eq!(read(&what, &mut sub).await, whole(key), "{what}");
		}
		drop((sub, track, route));
		soon(&what, remote.closed()).await;
		// It is gone for good, rather than each telling the next one that it is still there.
		kio::clock::sleep(Duration::from_secs(1)).await;
		let mut again = subscriber.consume().follow("cam", None).unwrap();
		assert!(kio::clock::timeout(Duration::from_secs(1), again.available()).await.is_err(), "{what}");
		for relay in relays {
			relay.close();
		}
	}
}

/// Either side asks the other to go, and what goes on goes on until then.
#[kio::test]
async fn a_session_drains() {
	for version in 4..=6 {
		let (chain, track) = chain(&[version, version], counted(), 1).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&chain.name, &mut sub).await, whole(0));
		chain.near.0.goaway(Goaway::new()).unwrap();
		let uri = "https://b.example/?jwt=abc".to_string();
		chain.relays[0].take(Op::Goaway { conn: chain.far.1, uri: uri.clone() });
		let got = soon(&chain.name, kio::wait(|waiter| chain.far.0.draining().poll(waiter))).await.unwrap();
		assert_eq!(got.uri(), uri, "{}", chain.name);
		write(&track, 1);
		assert_eq!(read(&chain.name, &mut sub).await, whole(1), "{}", chain.name);
		chain.close();
	}
}

/// Whatever one side makes of its session, the other one's stays, and nothing leaks.
#[kio::test]
async fn a_bent_session_harms_only_itself() {
	for seed in 0..60 {
		let version = 1 + seed % 6;
		let (chain, track) = chain(&[version, version], counted(), 3).await;
		let (bent, other) = if seed % 4 < 2 { (chain.near.1, chain.far.1) } else { (chain.far.1, chain.near.1) };
		chain.relays[0].bend(bent, seed + 1, 4);
		let sub = kio::clock::timeout(Duration::from_secs(1), chain.remote.track("video").unwrap().subscribe(live())).await;
		if let Ok(Ok(mut sub)) = sub {
			for key in 3..9 {
				write(&track, key);
				if let Ok(Ok(Some(mut group))) = kio::clock::timeout(Duration::from_millis(150), sub.recv_group()).await {
					while let Ok(Ok(Some(_))) = kio::clock::timeout(Duration::from_millis(150), group.read_frame()).await {}
				}
			}
		}
		assert!(chain.relays[0].is_open(other), "seed {seed}");
		chain.close();
	}
}
