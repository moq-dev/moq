//! A relay in Rattle between a publisher and a subscriber of the `moq-net` that ships, both on moq-lite-07.

// Miri would run all of `moq-net` too, which takes it hours. It has `pinned.rs`.
#![cfg(not(miri))]

mod relay;

use std::time::Duration;

use bytes::Bytes;
use moq_net::{
	Session, Timescale, Timestamp, broadcast::{self, Kind, Listed, TracksEvent},
	datagram::{self, Datagram},
	frame::Frame,
	goaway::Goaway,
	origin::{self, RouteOptions},
	track::{self, Compression, Info, Order, Range, Refresh, Start, Subscription},
	transport::poll::{RecvStream as _, SendStream as _, Session as _},
};
use lite07_cases::{Cut, LiveEnd, Op, Reply, State, serve_live_end_check};
use relay::{Relay, dial, dial_as, dial_from, link, origin, raw, soon};

fn timed() -> Info {
	Info::default().with_timescale(Timescale::MILLI).with_max_age(None)
}

fn ts(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

/// Writes a group of two frames, 5 ms apart, which spans the 100 ms from its key on.
fn write(track: &track::Producer, key: u64) {
	let mut group = track.append_group(Frame::new(ts(key), format!("{key}a"))).unwrap();
	group.write_frame(Frame::new(ts(key + 5), format!("{key}b"))).unwrap();
	group.finish_at(key + 100).unwrap();
}

/// The next group's start and all that is in it.
async fn read(sub: &mut track::Subscriber) -> Option<(u64, Vec<String>)> {
	let mut group = soon("a group", sub.recv_group()).await.unwrap()?;
	let mut frames = Vec::new();
	while let Some(frame) = soon("a frame", group.read_frame()).await.unwrap() {
		frames.push(String::from_utf8(frame.payload.to_vec()).unwrap());
	}
	Some((group.start, frames))
}

/// The keys of the next groups, in order, each of which has to be whole.
async fn read_keys(sub: &mut track::Subscriber, count: usize) -> Vec<u64> {
	let mut keys = Vec::new();
	for _ in 0..count {
		let Some((key, frames)) = read(sub).await else { break };
		assert_eq!(frames, [format!("{key}a"), format!("{key}b")]);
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
fn keys(start: u64, end: u64) -> Range {
	let mut range = Range::from(Start::Time(start));
	range.end = Some(end - 1);
	range
}

/// A publisher, the relay, and a subscriber that has the broadcast.
struct Chain {
	_publisher: origin::Producer,
	route: Option<origin::Route>,
	relays: Vec<Relay>,
	near: (Session, u64),
	far: (Session, u64),
	remote: broadcast::Consumer,
	/// Tracks that nobody writes any more, and that didn't end.
	idle: Vec<track::Producer>,
}

impl Chain {
	/// `write` makes the tracks before anybody comes.
	async fn new(relays: usize, make: impl FnOnce(&origin::Route)) -> Self {
		let (publisher, subscriber) = (origin(), origin());
		let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
		make(&route);
		route.announce().unwrap();
		let relays: Vec<_> = (1..=relays as u64).map(Relay::new).collect();
		for pair in relays.windows(2) {
			link(&pair[0], &pair[1], 7);
		}
		let near = dial(&relays[0], 7, Some(&publisher), None).await;
		let far = dial(relays.last().unwrap(), 7, None, Some(&subscriber)).await;
		let remote = follow(&subscriber).await;
		Self { _publisher: publisher, route: Some(route), relays, near, far, remote, idle: Vec::new() }
	}

	async fn subscribe(&self, subscription: Subscription) -> track::Subscriber {
		let track = self.remote.track("video").unwrap();
		soon("the track", track.subscribe(subscription)).await.unwrap()
	}

	/// How many bytes came to the relay from the publisher, and went to the subscriber.
	fn bytes(&self) -> (u64, u64) {
		(self.relays[0].bytes(self.near.1).0, self.relays.last().unwrap().bytes(self.far.1).1)
	}

	fn close(self) {
		for relay in &self.relays {
			relay.close();
		}
	}
}

async fn follow(subscriber: &origin::Producer) -> broadcast::Consumer {
	let mut follow = subscriber.consume().follow("cam", None).unwrap();
	soon("the broadcast", follow.available()).await.unwrap().unwrap()
}

/// A chain whose publisher wrote groups with these keys already.
async fn chain(relays: usize, info: Info, keys: &[u64]) -> (Chain, track::Producer) {
	let mut made = None;
	let chain = Chain::new(relays, |route| {
		let track = route.broadcast().create_track("video", info).unwrap();
		for key in keys {
			write(&track, *key);
		}
		made = Some(track);
	})
	.await;
	(chain, made.unwrap())
}

#[kio::test]
async fn a_live_track_goes_through() {
	for relays in [1, 3] {
		let (chain, track) = chain(relays, timed(), &[0]).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&mut sub).await, whole(0));
		for key in [100, 200, 300] {
			write(&track, key);
			assert_eq!(read(&mut sub).await, whole(key));
		}
		let end = track.finish().unwrap();
		assert_eq!(read(&mut sub).await, None);
		drop(end);
		chain.close();
	}
}

/// A frame is passed on as it comes, not once its group is whole.
#[kio::test]
async fn a_group_goes_through_frame_by_frame() {
	let (chain, track) = chain(1, timed(), &[]).await;
	let mut sub = chain.subscribe(live()).await;
	let mut group = track.append_group(Frame::new(ts(0), "0")).unwrap();
	let mut got = soon("a group", sub.recv_group()).await.unwrap().unwrap();
	for index in 0..10u64 {
		let frame = soon("a frame", got.read_frame()).await.unwrap().unwrap();
		assert_eq!(frame.payload, index.to_string());
		assert_eq!(frame.timestamp, ts(index * 10));
		if index < 9 {
			group.write_frame(Frame::new(ts(index * 10 + 10), (index + 1).to_string())).unwrap();
		}
	}
	group.finish_at(100).unwrap();
	assert!(soon("the end", got.read_frame()).await.unwrap().is_none());
	chain.close();
}

#[kio::test]
async fn a_large_frame_goes_through() {
	let (chain, track) = chain(2, timed(), &[]).await;
	let mut sub = chain.subscribe(live()).await;
	let large: Vec<u8> = (0..3_000_000u32).map(|it| (it.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
	track.append_group(Frame::new(ts(0), large.clone())).unwrap().finish_at(1).unwrap();
	let mut group = soon("a group", sub.recv_group()).await.unwrap().unwrap();
	let frame = soon("a frame", group.read_frame()).await.unwrap().unwrap();
	assert!(frame.payload == large);
	chain.close();
}

#[kio::test]
async fn a_subscriber_looks_back() {
	for relays in [1, 2] {
		let (chain, track) = chain(relays, timed(), &[0, 100, 200, 300]).await;
		let mut sub = chain.subscribe(range(Range::from(Start::Oldest))).await;
		assert_eq!(read_keys(&mut sub, 4).await, [0, 100, 200, 300]);
		write(&track, 400);
		assert_eq!(read(&mut sub).await, whole(400));
		chain.close();
	}
}

#[kio::test]
async fn a_bounded_range_ends() {
	for relays in [1, 2] {
		let (chain, _track) = chain(relays, timed(), &[0, 100, 200, 300]).await;
		let mut sub = chain.subscribe(range(keys(100, 300))).await;
		assert_eq!(read_keys(&mut sub, 3).await, [100, 200]);
		// What the relay has now is not asked for again.
		let before = chain.bytes();
		let mut sub = chain.subscribe(range(keys(100, 300))).await;
		assert_eq!(read_keys(&mut sub, 3).await, [100, 200]);
		assert_eq!(chain.bytes().0, before.0);
		chain.close();
	}
}

/// History in the background and the live edge at once, one of which goes and comes again.
#[kio::test]
async fn ranges_come_and_go() {
	let (chain, track) = chain(1, timed(), &[0, 100, 200, 300, 400]).await;
	let past = |start, end| keys(start, end).with_priority(-5).with_order(Order::Ascending);
	let now = Range::from(Start::LATEST).with_priority(5);
	let mut sub = chain.subscribe(Subscription::default().with_ranges([past(0, 200), now])).await;
	assert_eq!(read_keys(&mut sub, 3).await, [0, 100, 400]);

	sub.update(Subscription::default().with_ranges([past(0, 200), now, past(200, 400)])).unwrap();
	assert_eq!(read_keys(&mut sub, 2).await, [200, 300]);
	write(&track, 500);
	assert_eq!(read(&mut sub).await, whole(500));

	// Without the live one, only what is asked for comes.
	sub.update(Subscription::default().with_ranges([past(600, 700)])).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	write(&track, 600);
	write(&track, 700);
	assert_eq!(read_keys(&mut sub, 2).await, [600]);
	chain.close();
}

/// What is too old for the live range is still history to the one beside it.
#[kio::test]
async fn a_young_range_leaves_history_alone() {
	for (relays, is_ended) in [(1, false), (2, false), (1, true), (2, true)] {
		let (chain, track) = chain(relays, timed(), &[0, 100, 200, 300, 400]).await;
		let _kept = if is_ended { (None, Some(track.finish().unwrap())) } else { (Some(track), None) };
		let young = Range::from(Start::Live { min: None, max: Some(Duration::from_millis(50)) });
		let mut sub = chain.subscribe(Subscription::default().with_ranges([young, keys(0, 200)])).await;
		assert_eq!(read_keys(&mut sub, 3).await, [0, 100, 400]);
		chain.close();
	}
}

/// Nor does the track go on for ever, for want of a word on what both of them turn out to leave out.
#[kio::test]
async fn a_track_ends_though_its_history_starts_late() {
	let publisher = origin();
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let track = route.broadcast().create_track("video", timed()).unwrap();
	for key in [0, 100, 200, 300, 400] {
		write(&track, key);
	}
	route.announce().unwrap();
	let relay = Relay::new(1);
	let _near = dial_from(&relay, 7, &publisher, Duration::from_millis(200)).await;

	// The relay has the last two groups from someone who watches live, and has to ask far away for the others.
	let watcher = origin();
	let _watcher = dial(&relay, 7, None, Some(&watcher)).await;
	let there = follow(&watcher).await.track("video").unwrap();
	let mut watching = soon("the watcher", there.subscribe(live())).await.unwrap();
	assert_eq!(read(&mut watching).await, whole(400));
	write(&track, 500);
	assert_eq!(read(&mut watching).await, whole(500));
	let _end = track.finish().unwrap();
	assert_eq!(read(&mut watching).await, None);

	let subscriber = origin();
	let _far = dial(&relay, 7, None, Some(&subscriber)).await;
	let remote = follow(&subscriber).await.track("video").unwrap();
	let young = Range::from(Start::Live { min: None, max: Some(Duration::from_millis(50)) });
	let both = Subscription::default().with_ranges([young, keys(200, 400)]);
	let mut sub = soon("the track", remote.subscribe(both)).await.unwrap();
	// The one at 400 goes on until what is 50 ms old.
	assert_eq!(read_keys(&mut sub, 4).await, [200, 300, 400, 500]);
	assert_eq!(read(&mut sub).await, None);
	relay.close();
}

/// A range that is replaced takes its open group with it.
#[kio::test]
async fn a_replaced_range_ends_its_group() {
	let (chain, track) = chain(1, timed(), &[0, 100]).await;
	let mut open = track.append_group(Frame::new(ts(200), "a")).unwrap();
	let mut sub = chain.subscribe(live()).await;
	let mut got = soon("the open group", sub.recv_group()).await.unwrap().unwrap();
	assert_eq!(soon("its frame", got.read_frame()).await.unwrap().unwrap().payload, "a");
	sub.update(range(keys(0, 200))).unwrap();
	assert_eq!(read_keys(&mut sub, 2).await, [0, 100]);
	let before = chain.relays[0].bytes(chain.far.1);
	open.write_frame(Frame::new(ts(200), "b".repeat(100_000))).unwrap();
	open.finish_at(300).unwrap();
	kio::clock::sleep(Duration::from_millis(200)).await;
	let after = chain.relays[0].bytes(chain.far.1);
	assert!(after.1 - before.1 < 10_000, "{before:?} to {after:?}");
	chain.close();
}

/// A subscriber who wants a new group has the publisher begin one.
#[kio::test]
async fn a_refresh_reaches_the_publisher() {
	for relays in [1, 2] {
		let info = timed().with_refresh(Refresh::default().with_ratio(1000).with_interval(Duration::from_millis(100)));
		let (chain, track) = chain(relays, info, &[0]).await;
		let mut sub = chain.subscribe(live()).await;
		assert_eq!(read(&mut sub).await, whole(0));
		let demand = track.demand();
		let mut wanted = Box::pin(async { demand.refresh().await });
		assert!(kio::clock::timeout(Duration::from_secs(1), &mut wanted).await.is_err());
		soon("the request", sub.refresh()).await.unwrap();
		soon("the publisher", wanted).await.unwrap();
		write(&track, 100);
		assert_eq!(read(&mut sub).await, whole(100));
		chain.close();
	}
}

/// Groups that are too old for one subscriber are left out, and are not gone for the next.
#[kio::test]
async fn old_groups_are_only_left_out() {
	for relays in [1, 2] {
		let (chain, track) = chain(relays, timed(), &[0, 100, 200, 300, 400]).await;
		let young = Range::from(Start::Live { min: None, max: Some(Duration::from_millis(150)) });
		let mut sub = chain.subscribe(range(young)).await;
		let mut got = Vec::new();
		while got.last() != Some(&400) {
			got.push(read(&mut sub).await.unwrap().0);
			got.sort();
		}
		assert!(!got.contains(&0) && !got.contains(&100), "{got:?}");
		let mut sub = chain.subscribe(range(Range::from(Start::Oldest))).await;
		assert_eq!(read_keys(&mut sub, 5).await, [0, 100, 200, 300, 400]);
		write(&track, 500);
		assert_eq!(read(&mut sub).await, whole(500));
		chain.close();
	}
}

/// A gap that the publisher declares stays one.
#[kio::test]
async fn a_gap_between_groups_is_known() {
	let (chain, track) = chain(1, timed(), &[0, 100]).await;
	write(&track, 1000);
	let mut sub = chain.subscribe(range(Range::from(Start::Oldest))).await;
	assert_eq!(read_keys(&mut sub, 3).await, [0, 100, 1000]);
	let end = track.finish().unwrap();
	assert_eq!(read(&mut sub).await, None);
	drop(end);
	chain.close();
}

/// What a track is arrives as its publisher said, and without the payload if nobody wants that.
#[kio::test]
async fn a_track_is_described_verbatim() {
	let info = Info::default()
		.with_timescale(Timescale::new(90_000).unwrap())
		.with_max_age(Duration::from_secs(7))
		.with_priority(3)
		.with_refresh(Refresh::default().with_ratio(4).with_interval(Duration::from_secs(2)));
	let expected = info.clone();
	let mut track = None;
	let chain = Chain::new(2, |route| track = route.broadcast().create_track("video", info)).await;
	let got = soon("the info", chain.remote.track("video").unwrap().info()).await.unwrap();
	assert_eq!(got.timescale, expected.timescale);
	assert_eq!(got.max_age, expected.max_age);
	assert_eq!(got.priority, expected.priority);
	assert_eq!(got.refresh, expected.refresh);
	assert!(soon("a refusal", chain.remote.track("audio").unwrap().info()).await.is_err());
	assert!(soon("a refusal", chain.remote.track("audio").unwrap().subscribe(live())).await.is_err());
	drop(track);
	chain.close();
}

/// A compressed track stays as its publisher compressed it, and each frame still says how large it is.
#[kio::test]
async fn a_compressed_track_goes_through() {
	let (chain, track) = chain(2, timed().with_compression(Compression::Deflate), &[]).await;
	let mut sub = chain.subscribe(live()).await;
	let large = "all alike ".repeat(2000);
	let mut group = track.append_group(Frame::new(ts(0), large.clone())).unwrap();
	group.write_frame(Frame::new(ts(5), large.clone())).unwrap();
	group.finish_at(100).unwrap();
	let mut got = soon("a group", sub.recv_group()).await.unwrap().unwrap();
	for _ in 0..2 {
		assert_eq!(soon("a frame", got.read_frame()).await.unwrap().unwrap().payload, large);
	}
	let (from, to) = chain.bytes();
	assert!(from < 2000 && to < 2000, "{from} {to}");

	// The headers alone say the size before it was compressed.
	let meta = chain.remote.meta("video").unwrap();
	let mut meta = soon("the headers", meta.subscribe(range(Range::from(Start::Oldest)))).await.unwrap();
	let mut group = soon("a group", meta.recv_group()).await.unwrap().unwrap();
	let frame = soon("a frame", group.next_header()).await.unwrap().unwrap();
	assert_eq!(frame.size, large.len() as u64);
	chain.close();
}

/// Whoever wants only headers has no payload sent on any hop, and payload readers don't get theirs from those.
#[kio::test]
async fn headers_cross_without_payload() {
	let (chain, track) = chain(2, timed(), &[]).await;
	let meta = chain.remote.meta("video").unwrap();
	let mut one = soon("the headers", meta.subscribe(live())).await.unwrap();
	let write = |key: u64| {
		let mut group = track.append_group(Frame::new(ts(key), vec![7; 50_000])).unwrap();
		group.write_frame(Frame::new(ts(key + 5), vec![8; 60_000])).unwrap();
		group.finish_at(key + 100).unwrap();
	};
	for key in [0, 100, 200] {
		write(key);
		let mut group = soon("a group", one.recv_group()).await.unwrap().unwrap();
		assert_eq!(group.start, key);
		for (at, size) in [(key, 50_000), (key + 5, 60_000)] {
			let frame = soon("a frame", group.next_header()).await.unwrap().unwrap();
			assert_eq!((frame.timestamp, frame.size), (ts(at), size));
		}
		assert!(soon("the end", group.next_header()).await.unwrap().is_none());
	}
	let (from, to) = chain.bytes();
	assert!(from < 3000 && to < 3000, "{from} {to}");

	let mut sub = chain.subscribe(live()).await;
	let mut group = soon("a group", sub.recv_group()).await.unwrap().unwrap();
	assert_eq!(soon("a frame", group.read_frame()).await.unwrap().unwrap().payload.len(), 50_000);
	chain.close();
}

/// Two subscribers of one track cost its publisher as much as one.
#[kio::test]
async fn subscribers_share() {
	let (chain, track) = chain(1, timed(), &[]).await;
	let other = origin();
	let _other = dial(&chain.relays[0], 7, None, Some(&other)).await;
	let mut one = chain.subscribe(live()).await;
	let remote = follow(&other).await;
	let mut two = soon("the track", remote.track("video").unwrap().subscribe(live())).await.unwrap();
	kio::clock::sleep(Duration::from_millis(50)).await;
	let before = chain.bytes().0;
	track.append_group(Frame::new(ts(0), vec![1; 100_000])).unwrap().finish_at(1).unwrap();
	for sub in [&mut one, &mut two] {
		let mut group = soon("a group", sub.recv_group()).await.unwrap().unwrap();
		assert_eq!(soon("a frame", group.read_frame()).await.unwrap().unwrap().payload.len(), 100_000);
	}
	assert!(chain.bytes().0 - before < 110_000);
	drop((one, two));
	let mut demand = track.demand();
	while soon("nobody to read", demand.wanted_changed()).await.unwrap() {}
	chain.close();
}

/// A broadcast that ends is gone everywhere, and its track before that.
#[kio::test]
async fn a_broadcast_ends() {
	let (mut chain, track) = chain(2, timed(), &[0]).await;
	let mut sub = chain.subscribe(live()).await;
	assert_eq!(read(&mut sub).await, whole(0));
	let end = track.finish().unwrap();
	assert_eq!(read(&mut sub).await, None);
	drop((end, chain.route.take()));
	soon("the end of the broadcast", chain.remote.closed()).await;
	chain.close();
}

/// The publisher's session goes, which fails whoever reads.
#[kio::test]
async fn a_publisher_goes() {
	let (chain, _track) = chain(1, timed(), &[0]).await;
	let mut sub = chain.subscribe(live()).await;
	assert_eq!(read(&mut sub).await, whole(0));
	chain.relays[0].cut(chain.near.1);
	kio::clock::sleep(Duration::from_secs(5)).await;
	assert!(chain.relays[0].is_open(chain.far.1));
	chain.close();
}

/// Whether the broadcast is there for a while.
async fn is_there(subscriber: &origin::Producer) -> bool {
	let mut follow = subscriber.consume().follow("cam", None).unwrap();
	kio::clock::timeout(Duration::from_secs(1), follow.available()).await.is_ok()
}

/// A token says what its session may publish and subscribe to.
#[kio::test]
async fn a_token_sets_the_scope() {
	let relay = Relay::new(1);
	for (token, publish, subscribe) in [("all", "", ""), ("cam", "cam", "cam"), ("other", "other", "other")] {
		relay.take(Op::Allow { token: token.into(), publish: publish.into(), subscribe: subscribe.into() });
	}
	let publisher = origin();
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let track = route.broadcast().create_track("video", timed()).unwrap();
	route.announce().unwrap();

	// Whoever may publish only something else brings nothing.
	let nobody = origin();
	let _nobody = dial_as(&relay, 7, None, Some(&nobody), "all").await;
	let refused = dial_as(&relay, 7, Some(&publisher), None, "other").await;
	assert!(!is_there(&nobody).await);
	drop(refused);

	let _near = dial_as(&relay, 7, Some(&publisher), None, "cam").await;
	let mut key = 0;
	for (token, may) in [("all", true), ("cam", true), ("other", false), ("unknown", false)] {
		let subscriber = origin();
		let _far = dial_as(&relay, 7, None, Some(&subscriber), token).await;
		assert_eq!(is_there(&subscriber).await, may, "{token}");
		if may {
			let remote = follow(&subscriber).await;
			let mut sub = soon("the track", remote.track("video").unwrap().subscribe(live())).await.unwrap();
			write(&track, key);
			assert_eq!(read(&mut sub).await, whole(key));
			key += 100;
		}
	}
	relay.close();
}

/// Three relays that all know each other lose the one way after the other, and the track goes on.
#[kio::test]
async fn the_next_route_takes_over() {
	let (publisher, subscriber) = (origin(), origin());
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let track = route.broadcast().create_track("video", timed()).unwrap();
	route.announce().unwrap();
	let [a, b, c] = [1, 2, 3].map(Relay::new);
	let (direct, _) = link(&a, &c, 7);
	link(&a, &b, 7);
	link(&b, &c, 7);
	let _near = dial(&a, 7, Some(&publisher), None).await;
	let _far = dial(&c, 7, None, Some(&subscriber)).await;
	let remote = follow(&subscriber).await;
	let mut sub = soon("the track", remote.track("video").unwrap().subscribe(live())).await.unwrap();
	let mut key = 0;
	let mut go = async |count: u64| {
		for _ in 0..count {
			write(&track, key);
			assert_eq!(read(&mut sub).await, whole(key));
			key += 100;
		}
	};
	go(3).await;
	a.cut(direct);
	go(1).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	go(3).await;
	// The first way comes back, and the other one goes.
	link(&a, &c, 7);
	kio::clock::sleep(Duration::from_secs(1)).await;
	go(3).await;
	for relay in [a, b, c] {
		relay.close();
	}
}

/// One publisher at two relays, the nearer of which goes away.
#[kio::test]
async fn a_publisher_reaches_two_relays() {
	let (publisher, subscriber) = (origin(), origin());
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let track = route.broadcast().create_track("video", timed()).unwrap();
	route.announce().unwrap();
	let (a, b) = (Relay::new(1), Relay::new(2));
	link(&a, &b, 7);
	let (_one, near) = dial(&a, 7, Some(&publisher), None).await;
	let _other = dial(&b, 7, Some(&publisher), None).await;
	let _far = dial(&a, 7, None, Some(&subscriber)).await;
	let remote = follow(&subscriber).await;
	let mut sub = soon("the track", remote.track("video").unwrap().subscribe(live())).await.unwrap();
	for key in [0, 100] {
		write(&track, key);
		assert_eq!(read(&mut sub).await, whole(key));
	}
	a.cut(near);
	for key in [200, 300, 400] {
		write(&track, key);
		assert_eq!(read(&mut sub).await, whole(key));
	}
	a.close();
	b.close();
}

/// Either side asks the other to go, and what goes on goes on until then.
#[kio::test]
async fn a_session_drains() {
	let (chain, track) = chain(1, timed(), &[0]).await;
	let mut sub = chain.subscribe(live()).await;
	assert_eq!(read(&mut sub).await, whole(0));
	chain.near.0.goaway(Goaway::new()).unwrap();
	let uri = "https://b.example/?jwt=abc".to_string();
	chain.relays[0].take(Op::Goaway { conn: chain.far.1, uri: uri.clone() });
	let got = soon("the goaway", kio::wait(|waiter| chain.far.0.draining().poll(waiter))).await.unwrap();
	assert_eq!(got.uri(), uri);
	write(&track, 100);
	assert_eq!(read(&mut sub).await, whole(100));
	chain.close();
}

/// Whatever one side makes of its session, the other one's stays, and nothing leaks.
#[kio::test]
async fn a_bent_session_harms_only_itself() {
	for seed in 0..60 {
		let (chain, track) = chain(1, timed(), &[0, 100, 200]).await;
		let (bent, other) = if seed % 2 == 0 { (chain.near.1, chain.far.1) } else { (chain.far.1, chain.near.1) };
		chain.relays[0].bend(bent, seed + 1, 4);
		let remote = chain.remote.clone();
		let reader = kio::clock::sim::spawn(async move {
			for start in [Start::Oldest, Start::LATEST, Start::Time(100)] {
				let Ok(track) = remote.track("video") else { return };
				let sub = kio::clock::timeout(Duration::from_millis(300), track.subscribe(range(Range::from(start)))).await;
				let Ok(Ok(mut sub)) = sub else { continue };
				for _ in 0..4 {
					let next = kio::clock::timeout(Duration::from_millis(300), sub.recv_group()).await;
					let Ok(Ok(Some(mut group))) = next else { break };
					while let Ok(Ok(Some(_))) = kio::clock::timeout(Duration::from_millis(300), group.read_frame()).await {}
				}
			}
		});
		for key in 3..12 {
			write(&track, key * 100);
			kio::clock::sleep(Duration::from_millis(150)).await;
		}
		reader.await.expect("reader panicked");
		assert!(chain.relays[0].is_open(other), "seed {seed}");
		chain.close();
	}
}

fn voice() -> datagram::Info {
	datagram::Info::default().with_timescale(Timescale::MILLI).with_priority(3)
}

/// A chain whose publisher has a datagram track.
async fn voices(relays: usize) -> (Chain, datagram::Producer) {
	let (mut made, mut idle) = (None, None);
	let mut chain = Chain::new(relays, |route| {
		// The other kind of track may have the same name.
		let track = route.broadcast().create_track("voice", timed()).unwrap();
		write(&track, 0);
		idle = Some(track);
		made = route.broadcast().create_datagrams("voice", voice());
	})
	.await;
	chain.idle.extend(idle);
	(chain, made.unwrap())
}

async fn hear(consumer: &mut datagram::Consumer) -> Option<Datagram> {
	soon("a datagram", consumer.recv()).await.unwrap()
}

#[kio::test]
async fn datagrams_go_through() {
	for relays in [1, 3] {
		let (chain, mut track) = voices(relays).await;
		let mut consumer = chain.remote.datagrams("voice").unwrap();
		assert_eq!(soon("its info", consumer.info()).await.unwrap(), voice());
		// Nobody says when the publisher has a reader but it itself.
		soon("a reader", kio::wait(|waiter| track.poll_priority_changed(waiter))).await;
		for (at, payload) in [&b"one"[..], b"", &[7; 1100]].into_iter().enumerate() {
			let datagram = Datagram::new(ts(at as u64 * 20), payload.to_vec());
			track.write(datagram.clone()).unwrap();
			assert_eq!(hear(&mut consumer).await, Some(datagram));
		}
		track.finish();
		assert_eq!(hear(&mut consumer).await, None);
		chain.close();
	}
}

/// Any number of readers take one subscription, which is wanted as much as whoever wants it the most.
#[kio::test]
async fn datagrams_have_one_source() {
	let (chain, mut track) = voices(1).await;
	let other = origin();
	let _other = dial(&chain.relays[0], 7, None, Some(&other)).await;
	let (mut one, mut two) = (chain.remote.datagrams("voice").unwrap(), follow(&other).await.datagrams("voice").unwrap());
	for it in [&one, &two] {
		assert_eq!(soon("its info", it.info()).await.unwrap(), voice());
	}
	for (first, second) in [(5, 0), (5, 9), (1, 2)] {
		one.set_priority(first);
		two.set_priority(second);
		soon("the priority", kio::wait(|waiter| {
			while let std::task::Poll::Ready(priority) = track.poll_priority_changed(waiter) {
				if priority == Some(first.max(second)) {
					return std::task::Poll::Ready(());
				}
			}
			std::task::Poll::Pending
		}))
		.await;
	}
	let before = chain.bytes().0;
	let datagram = Datagram::new(ts(20), vec![1; 1000]);
	track.write(datagram.clone()).unwrap();
	assert_eq!(hear(&mut one).await, Some(datagram.clone()));
	assert_eq!(hear(&mut two).await, Some(datagram));
	assert!(chain.bytes().0 - before < 1100, "it came twice");
	drop((one, two));
	soon("nobody", kio::wait(|waiter| {
		while let std::task::Poll::Ready(priority) = track.poll_priority_changed(waiter) {
			if priority.is_none() {
				return std::task::Poll::Ready(());
			}
		}
		std::task::Poll::Pending
	}))
	.await;
	chain.close();
}

#[kio::test]
async fn unknown_datagrams_are_refused() {
	let (chain, _track) = chain(1, timed(), &[0]).await;
	let refused = match chain.remote.datagrams("nothing") {
		Ok(consumer) => soon("the refusal", consumer.info()).await.is_err(),
		Err(_) => true,
	};
	assert!(refused);
	chain.close();
}

/// Datagrams move to another path once the one that they came by is gone.
#[kio::test]
async fn datagrams_survive_a_lost_path() {
	let (publisher, subscriber) = (origin(), origin());
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let mut track = route.broadcast().create_datagrams("voice", voice()).unwrap();
	route.announce().unwrap();
	let (a, b) = (Relay::new(1), Relay::new(2));
	link(&a, &b, 7);
	let (_one, near) = dial(&a, 7, Some(&publisher), None).await;
	let _other = dial(&b, 7, Some(&publisher), None).await;
	let _far = dial(&a, 7, None, Some(&subscriber)).await;
	let mut consumer = follow(&subscriber).await.datagrams("voice").unwrap();
	assert_eq!(soon("its info", consumer.info()).await.unwrap(), voice());
	track.write(Datagram::new(ts(0), "first")).unwrap();
	assert_eq!(hear(&mut consumer).await.unwrap().payload, "first");
	a.cut(near);
	kio::clock::sleep(Duration::from_secs(1)).await;
	track.write(Datagram::new(ts(20), "second")).unwrap();
	assert_eq!(hear(&mut consumer).await.unwrap().payload, "second");
	a.close();
	b.close();
}

/// A moq-lite-07 bare FIN (no GROUP_END) delivers every frame via plain FIN while storing `Cause::Closed` in `LiveTrack`
/// and `Cut::Truncated` in `GroupCache` so late readers still ask upstream; a stream reset between frames propagates as a reset.
#[kio::test]
async fn bare_fin_and_reset_between_frames_from_lite07() {
	// Case 1: bare FIN (`group.finish()` without `finish_at` sends plain FIN without GROUP_END on moq-lite-07).
	{
		let (chain, track) = chain(1, timed(), &[]).await;
		let mut sub = chain.subscribe(live()).await;
		let mut group = track.append_group(Frame::new(ts(0), "a")).unwrap();
		group.write_frame(Frame::new(ts(5), "b")).unwrap();
		group.write_frame(Frame::new(ts(10), "c")).unwrap();
		let mut got = soon("a group", sub.recv_group()).await.unwrap().unwrap();
		for expected in ["a", "b", "c"] {
			let frame = soon("a frame", got.read_frame()).await.unwrap().unwrap();
			assert_eq!(frame.payload, expected);
		}
		#[allow(deprecated)]
		let _finished = group.finish().unwrap();
		assert!(
			soon("plain FIN", got.read_frame()).await.unwrap().is_none(),
			"bare FIN must arrive cleanly without resetting downstream"
		);
		assert_eq!(chain.relays[0].resets_sent(chain.far.1), 0, "bare FIN must not reset downstream");
		assert_eq!(
			chain.relays[0].take(Op::Inspect { path: "cam".into(), track: "video".into(), key: 0 }),
			Reply::Group { live: Some(LiveEnd::Closed), cached: Some(State::Incomplete(Cut::Truncated)) }
		);

		// A fresh late reader asking for group 0 must still ask upstream (Cut::Truncated is not a direct cache hit).
		let other = origin();
		let _other = dial(&chain.relays[0], 7, None, Some(&other)).await;
		let remote = follow(&other).await;
		kio::clock::sleep(Duration::from_millis(50)).await;
		let before = chain.bytes().0;
		let mut late = soon("late track", remote.track("video").unwrap().subscribe(range(keys(0, 100)))).await.unwrap();
		let mut late_group = soon("late group", late.recv_group()).await.unwrap().unwrap();
		let mut late_frames = Vec::new();
		while let Some(frame) = soon("late frame", late_group.read_frame()).await.unwrap() {
			late_frames.push(String::from_utf8(frame.payload.to_vec()).unwrap());
		}
		assert_eq!(late_frames, ["a", "b", "c"]);
		assert!(chain.bytes().0 > before, "late reader must ask upstream for bare-FIN Cut::Truncated group");
		chain.close();
	}

	// Case 2: stream reset cleanly between frames propagates as a stream reset (never a clean FIN).
	{
		let (chain, track) = chain(1, timed(), &[]).await;
		let mut sub = chain.subscribe(live()).await;
		let mut group = track.append_group(Frame::new(ts(0), "a")).unwrap();
		group.write_frame(Frame::new(ts(5), "b")).unwrap();
		group.write_frame(Frame::new(ts(10), "c")).unwrap();
		let mut got = soon("a group", sub.recv_group()).await.unwrap().unwrap();
		for expected in ["a", "b", "c"] {
			let frame = soon("a frame", got.read_frame()).await.unwrap().unwrap();
			assert_eq!(frame.payload, expected);
		}
		assert_eq!(chain.relays[0].resets_sent(chain.far.1), 0);
		chain.relays[0].reset_last_uni(chain.near.1);
		assert_eq!(
			chain.relays[0].take(Op::Inspect { path: "cam".into(), track: "video".into(), key: 0 }),
			Reply::Group { live: Some(LiveEnd::Truncated), cached: Some(State::Incomplete(Cut::Truncated)) }
		);
		// Let the relay flush the downstream stream reset; the moq-net subscriber recovers via re-fetch
		// and receives frame "d" (which a masked clean FIN would have permanently truncated at "c").
		kio::clock::sleep(Duration::from_millis(50)).await;
		assert!(
			chain.relays[0].resets_sent(chain.far.1) > 0,
			"stream reset between frames must reset the downstream group stream"
		);
		group.write_frame(Frame::new(ts(15), "d")).unwrap();
		group.finish_at(20).unwrap();
		let frame_d = soon("recovered frame d", got.read_frame()).await.unwrap().unwrap();
		assert_eq!(frame_d.payload, "d");
		assert!(soon("group end", got.read_frame()).await.unwrap().is_none());
		chain.close();
	}
}

/// Checks `moq_wire_lite::serve::Serving` across live and late (held) viewers, peer vs local sources, and sinks with or
/// without `GROUP_END` (`moq-lite-07` vs `01..06`), with an empty `Closes`:
/// - reverse `Cause::Closed` (e.g., from `moq-lite-08` or `moq-transport`) stays a plain FIN for both live and late viewers,
///   while `Cause::Truncated` resets;
/// - local given-up groups (`Cause::Declared` / `Cut::Declared`) emit non-claiming FIN only when `has_group_end` is true, and
///   reset when `has_group_end` is false so `moq-lite-01..06` never caches an aborted group as complete.
#[test]
fn reverse_cause_closed_stays_plain_fin_through_moq_wire_lite() {
	for has_group_end in [true, false] {
		for is_late in [false, true] {
			assert!(
				serve_live_end_check(false, true, is_late, has_group_end),
				"peer Cause::Closed must forward as plain FIN (is_late={is_late}, has_group_end={has_group_end})"
			);
			assert!(
				serve_live_end_check(false, false, is_late, has_group_end),
				"peer Cause::Truncated must forward as reset (is_late={is_late}, has_group_end={has_group_end})"
			);
			assert!(
				serve_live_end_check(true, false, is_late, has_group_end),
				"local Declared must respect has_group_end (is_late={is_late}, has_group_end={has_group_end})"
			);
		}
	}
}

/// moq-lite-07 Tracks Stream (0x8) relays initial track and datagram listings, Synced, live additions, removals, finishes,
/// and clean broadcast end across single and multi-hop relays.
#[kio::test]
async fn tracks_listing_goes_through() {
	for relays in [1, 3] {
		let mut video = None;
		let mut dg = None;
		let mut chain = Chain::new(relays, |route| {
			video = route.broadcast().create_track("video", timed());
			dg = route.broadcast().create_datagrams("voice", voice());
		})
		.await;
		let video = video.unwrap();
		let dg = dg.unwrap();

		let mut listing = chain.remote.tracks().unwrap();
		let mut initial = std::collections::HashMap::new();
		loop {
			match soon("initial tracks event", listing.next()).await.unwrap().unwrap() {
				TracksEvent::Added { name, info, .. } => {
					initial.insert((info.kind(), name.to_string()), info);
				}
				TracksEvent::Synced => break,
				other => panic!("unexpected before Synced: {other:?}"),
			}
		}
		assert_eq!(initial.len(), 2, "relays={relays}: {initial:?}");
		match initial.get(&(Kind::Track, "video".into())).unwrap() {
			Listed::Track(info) => assert_eq!(info.timescale, Some(Timescale::MILLI)),
			other => panic!("expected Track, got {other:?}"),
		}
		match initial.get(&(Kind::Datagrams, "voice".into())).unwrap() {
			Listed::Datagrams(info) => assert_eq!(*info, voice()),
			other => panic!("expected Datagrams, got {other:?}"),
		}

		// Live add, finish, and drop (remove).
		let audio = chain.route.as_ref().unwrap().broadcast().create_track("audio", timed()).unwrap();
		match soon("audio added", listing.next()).await.unwrap().unwrap() {
			TracksEvent::Added { name, info, .. } => {
				assert_eq!(name.as_ref(), "audio");
				assert_eq!(info.kind(), Kind::Track);
			}
			other => panic!("expected Added audio, got {other:?}"),
		}

		// Dropping the Finished guard removes the finished track from the broadcast's inventory and emits TRACKS_FINISH.
		drop(video.finish().unwrap());
		match soon("video finished", listing.next()).await.unwrap().unwrap() {
			TracksEvent::Finished { kind, name, .. } => {
				assert_eq!((kind, name.as_ref()), (Kind::Track, "video"));
			}
			other => panic!("expected Finished video, got {other:?}"),
		}

		drop(audio);
		match soon("audio removed", listing.next()).await.unwrap().unwrap() {
			TracksEvent::Removed { kind, name, .. } => {
				assert_eq!((kind, name.as_ref()), (Kind::Track, "audio"));
			}
			other => panic!("expected Removed audio, got {other:?}"),
		}

		dg.finish();
		match soon("voice finished", listing.next()).await.unwrap().unwrap() {
			TracksEvent::Finished { kind, name, .. } => {
				assert_eq!((kind, name.as_ref()), (Kind::Datagrams, "voice"));
			}
			other => panic!("expected Finished voice, got {other:?}"),
		}

		drop(chain.route.take());
		assert!(soon("tracks stream end", listing.next()).await.unwrap().is_none(), "relays={relays}");
		chain.close();
	}
}

/// A Tracks Stream survives route failover and reconciles stale tracks; a 0.22.3 peer that did not offer TRACK_RESYNC in SETUP
/// receives no TRACKS_INCOMPLETE (0x5) and no repeat SYNCED (0x4) while still getting live updates.
#[kio::test]
async fn tracks_listing_survives_route_failover_and_compat_peer() {
	let (publisher, subscriber) = (origin(), origin());
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let video = route.broadcast().create_track("video", timed()).unwrap();
	route.announce().unwrap();

	let (a, b) = (Relay::new(1), Relay::new(2));
	link(&a, &b, 7);
	let (_one, near) = dial(&a, 7, Some(&publisher), None).await;
	let _other = dial(&b, 7, Some(&publisher), None).await;
	let _far = dial(&a, 7, None, Some(&subscriber)).await;

	// Standard moq-lite-07 moq-net subscriber (offers TRACK_RESYNC).
	let mut listing = follow(&subscriber).await.tracks().unwrap();
	let mut saw_video = false;
	loop {
		match soon("initial event", listing.next()).await.unwrap().unwrap() {
			TracksEvent::Added { name, .. } if name.as_ref() == "video" => saw_video = true,
			TracksEvent::Synced => break,
			other => panic!("unexpected: {other:?}"),
		}
	}
	assert!(saw_video);

	// Raw 0.22.3 peer omitting TRACK_RESYNC in SETUP (empty Setup = [1, 1, 0]).
	let (compat, compat_id) = raw(&a, 7);
	let mut setup = compat.open_uni(Default::default()).await.unwrap();
	setup.write_chunk(Bytes::from_static(&[1, 1, 0])).await.unwrap();
	setup.finish().unwrap();
	// Accept relay's AUTH stream and grant full scope.
	let (mut verdict, _auth_recv) = soon("compat relay auth", compat.accept_bi()).await.unwrap();
	verdict.write_chunk(Bytes::from_static(&[0, 5, 1, 0, 1, 0, 0])).await.unwrap();
	// Present empty token to relay.
	let (mut auth_send, _auth_verdict) = compat.open_bi(Default::default()).await.unwrap();
	auth_send.write_chunk(Bytes::from_static(&[7, 1, 0])).await.unwrap();
	kio::clock::sleep(Duration::from_millis(50)).await;

	// Open TRACKS (0x8) for "cam" on compat peer.
	let (mut tracks_send, mut tracks_recv) = compat.open_bi(Default::default()).await.unwrap();
	tracks_send.write_chunk(Bytes::from_static(&[8, 7, 3, b'c', b'a', b'm', 0, 0, 0])).await.unwrap();
	let mut compat_buf = Vec::new();
	soon("compat initial sync", async {
		while !compat_buf.windows(2).any(|w| w == [4, 0]) {
			let chunk = tracks_recv.read_chunk(4096).await.unwrap().unwrap();
			compat_buf.extend_from_slice(&chunk);
		}
	})
	.await;
	let initial_len = compat_buf.len();

	// Fail over from direct path `near` to relay `b`, then add a new track "extra".
	a.cut(near);
	kio::clock::sleep(Duration::from_millis(200)).await;
	let _extra = route.broadcast().create_track("extra", timed()).unwrap();

	// moq-net subscriber sees "extra" after failover (possibly after a re-Sync).
	loop {
		match soon("post-failover event", listing.next()).await.unwrap().unwrap() {
			TracksEvent::Added { name, .. } if name.as_ref() == "extra" => break,
			TracksEvent::Synced => {}
			other => panic!("unexpected after failover: {other:?}"),
		}
	}

	// Compat 0.22.3 peer sees ADD "extra" and NEVER sees TRACKS_INCOMPLETE ([5, 0]) or a second SYNCED ([4, 0]).
	soon("compat extra", async {
		while !compat_buf[initial_len..].windows(5).any(|w| w == b"extra") {
			let chunk = tracks_recv.read_chunk(4096).await.unwrap().unwrap();
			compat_buf.extend_from_slice(&chunk);
		}
	})
	.await;
	let after = &compat_buf[initial_len..];
	assert!(!after.windows(2).any(|w| w == [5, 0]), "0.22.3 peer must not receive TRACKS_INCOMPLETE: {after:?}");
	assert!(!after.windows(2).any(|w| w == [4, 0]), "0.22.3 peer must not receive repeat SYNCED: {after:?}");
	assert!(a.is_open(compat_id));

	drop((tracks_send, tracks_recv, auth_send, verdict, video, route));
	a.close();
	b.close();
}

/// A duplicate TRACKS stream on the same session cancels the older one; a moq-lite-06 upstream refuses TRACKS with NotSupported.
#[kio::test]
async fn tracks_listing_replaces_duplicate_and_refuses_older_upstream() {
	// 1) Duplicate TRACKS replacement on the same session.
	{
		let (chain, _track) = chain(1, timed(), &[]).await;
		let (peer, peer_id) = raw(&chain.relays[0], 7);
		let mut setup = peer.open_uni(Default::default()).await.unwrap();
		setup.write_chunk(Bytes::from_static(&[1, 1, 0])).await.unwrap();
		setup.finish().unwrap();
		let (mut verdict, _) = soon("relay auth", peer.accept_bi()).await.unwrap();
		verdict.write_chunk(Bytes::from_static(&[0, 5, 1, 0, 1, 0, 0])).await.unwrap();
		let (mut auth, _) = peer.open_bi(Default::default()).await.unwrap();
		auth.write_chunk(Bytes::from_static(&[7, 1, 0])).await.unwrap();
		kio::clock::sleep(Duration::from_millis(50)).await;

		let req = Bytes::from_static(&[8, 7, 3, b'c', b'a', b'm', 0, 0, 0]);
		let (mut s1, mut r1) = peer.open_bi(Default::default()).await.unwrap();
		s1.write_chunk(req.clone()).await.unwrap();
		let first = soon("first listing", r1.read_chunk(4096)).await.unwrap().unwrap();
		assert!(!first.is_empty());

		let (mut s2, mut r2) = peer.open_bi(Default::default()).await.unwrap();
		s2.write_chunk(req).await.unwrap();
		// Older listing stream r1 must be reset (Cancelled), while newer listing r2 gets ADD + SYNCED.
		let old_end = soon("old listing cancelled", async {
			loop {
				match r1.read_chunk(4096).await {
					Ok(Some(_)) => {}
					other => return other,
				}
			}
		})
		.await;
		assert!(old_end.is_err(), "older duplicate TRACKS stream must be reset, got {old_end:?}");
		let mut second = Vec::new();
		soon("second listing synced", async {
			while !second.windows(2).any(|w| w == [4, 0]) {
				second.extend_from_slice(&r2.read_chunk(4096).await.unwrap().unwrap());
			}
		})
		.await;
		assert!(chain.relays[0].is_open(peer_id));
		drop((s1, r1, s2, r2, auth, verdict));
		chain.close();
	}

	// 2) Upstream moq-lite-06 cannot serve TRACKS (0x8) -> refused cleanly with session intact.
	{
		let (publisher, subscriber) = (origin(), origin());
		let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
		let _track = route.broadcast().create_track("video", Info::default()).unwrap();
		route.announce().unwrap();
		let relay = Relay::new(1);
		let (_near, near_id) = dial(&relay, 6, Some(&publisher), None).await;
		let (_far, far_id) = dial(&relay, 7, None, Some(&subscriber)).await;
		let remote = follow(&subscriber).await;
		let mut listing = remote.tracks().unwrap();
		let err = soon("tracks refused on lite-06 upstream", listing.next()).await;
		assert!(err.is_err(), "expected refusal for lite-06 upstream, got {err:?}");
		assert!(relay.is_open(near_id) && relay.is_open(far_id));
		relay.close();
	}
}

/// Revoking a peer's subscribe token closes an active TRACKS stream with Unauthorized and blocks further track events.
#[kio::test]
async fn tracks_listing_enforces_revoked_scope() {
	let relay = Relay::new(1);
	relay.take(Op::Allow { token: b"cam".to_vec(), publish: "cam".into(), subscribe: "cam".into() });
	let publisher = origin();
	let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
	let _video = route.broadcast().create_track("video", timed()).unwrap();
	route.announce().unwrap();
	let _near = dial_as(&relay, 7, Some(&publisher), None, "cam").await;

	let (peer, peer_id) = raw(&relay, 7);
	let mut setup = peer.open_uni(Default::default()).await.unwrap();
	setup.write_chunk(Bytes::from_static(&[1, 1, 0])).await.unwrap();
	setup.finish().unwrap();
	let (mut verdict, _) = soon("relay auth", peer.accept_bi()).await.unwrap();
	verdict.write_chunk(Bytes::from_static(&[0, 5, 1, 0, 1, 0, 0])).await.unwrap();
	let (mut auth, _) = peer.open_bi(Default::default()).await.unwrap();
	auth.write_chunk(Bytes::from_static(&[7, 4, 3, b'c', b'a', b'm'])).await.unwrap();
	kio::clock::sleep(Duration::from_millis(50)).await;

	let (mut tracks_send, mut tracks_recv) = peer.open_bi(Default::default()).await.unwrap();
	tracks_send.write_chunk(Bytes::from_static(&[8, 7, 3, b'c', b'a', b'm', 0, 0, 0])).await.unwrap();
	let mut buf = Vec::new();
	soon("initial sync", async {
		while !buf.windows(2).any(|w| w == [4, 0]) {
			buf.extend_from_slice(&tracks_recv.read_chunk(4096).await.unwrap().unwrap());
		}
	})
	.await;

	// Withdraw token by resetting auth stream; relay must reset TRACKS stream and never send "secret".
	auth.reset(0);
	kio::clock::sleep(Duration::from_millis(50)).await;
	let _secret = route.broadcast().create_track("secret", timed()).unwrap();
	let mut after = Vec::new();
	let end = soon("tracks reset after revocation", async {
		loop {
			match tracks_recv.read_chunk(4096).await {
				Ok(Some(chunk)) => after.extend_from_slice(&chunk),
				other => return other,
			}
		}
	})
	.await;
	assert!(end.is_err(), "revoked TRACKS stream must reset, got {end:?}");
	assert!(!after.windows(6).any(|w| w == b"secret"), "secret leaked after revocation");
	assert!(relay.is_open(peer_id));
	drop((tracks_send, tracks_recv, verdict));
	relay.close();
}
