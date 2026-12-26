//! A snapshot reader whose newest group keeps losing its stream reads it again, rather than
//! waiting for a publisher that may not open another group for hundreds of updates.

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn, subscribed};
use moq_json::snapshot;
use moq_net::frame::Frame;
use moq_net::{Timescale, Timestamp, origin, track};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, task::Poll, time::Duration};

/// More resets than any bounded reader reaches.
const ALWAYS: usize = 1_000_000;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A publisher whose snapshot track a reader follows through a relay.
struct Chain {
	producer: snapshot::Producer<Value>,
	track: track::Producer,
	/// The publisher's session to the relay, then the relay's to the reader. The server sends.
	links: Vec<MockPair>,
	/// Each state the reader yielded, by its `n`.
	seen: Rc<RefCell<Vec<u64>>>,
	_hold: (Vec<origin::Producer>, origin::Route, kio::clock::sim::JoinHandle<()>),
}

impl Chain {
	/// The reader calls `latest` if told to `skip`, `next` otherwise, and reads `direct`ly off its
	/// session or through its own origin.
	async fn new(info: track::Info, config: snapshot::consumer::Config, skip: bool, direct: bool) -> Self {
		let origins = [origin(1), origin(2), origin(3)];
		let route = origins[0].route("room", origin::RouteOptions::hidden()).unwrap();
		let info = info
			.with_timescale(Timescale::SECOND)
			.with_refresh(track::Refresh::default().with_ratio(8));
		let track = route.broadcast().create_track("state", info).unwrap();
		route.announce().unwrap();
		let mut links = Vec::new();
		for pair in origins.windows(2) {
			let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
			options.server_publish = Some(pair[0].consume());
			options.client_subscribe = Some(pair[1].clone());
			links.push(connect_mock(options).await);
		}
		let mut follow = origins[2].consume().follow("room", None).unwrap();
		let mut remote = follow.available().await.unwrap().unwrap();
		if direct {
			remote = links[1].client.consume_broadcast("room").unwrap();
		}
		let mut reader = snapshot::Consumer::<Value>::new(remote.track("state").unwrap(), config);
		let seen = Rc::new(RefCell::new(Vec::new()));
		let log = seen.clone();
		let reading = kio::clock::sim::spawn(async move {
			while let Ok(Some(state)) = match skip {
				true => reader.latest().await,
				false => reader.next().await,
			} {
				log.borrow_mut().push(state.value["n"].as_u64().unwrap());
			}
		});
		subscribed(&track).await;
		Self {
			producer: snapshot::Producer::new(track.clone(), Default::default()),
			track,
			links,
			seen,
			_hold: (origins.into(), route, reading),
		}
	}

	/// Publish state `n` at `n` seconds, then let a second pass.
	async fn update(&mut self, n: u64) {
		let at = Timestamp::new(n, Timescale::SECOND).unwrap();
		// Keeps every delta under the refresh ratio, so a join never asks for a new group.
		let state = json!({ "n": n, "pad": "x".repeat(200) });
		self.producer.update(&state, at).unwrap();
		assert!(self.producer.poll_refresh(&kio::Waiter::noop()).is_pending());
		kio::clock::sleep(Duration::from_secs(1)).await;
	}

	fn seen(&self) -> Vec<u64> {
		self.seen.borrow().clone()
	}
}

/// Each update from the third loses the stream carrying it, on either side of the relay. The
/// reader has it within the second all the same, and the publisher opens no group for it.
#[kio::test]
async fn a_newest_group_lost_over_and_over_is_read_again() {
	for hop in [0, 1] {
		for skip in [true, false] {
			for compression in [track::Compression::None, track::Compression::Deflate] {
				let case = format!("hop {hop}, skip {skip}, {compression:?}");
				let info = track::Info::default().with_compression(compression);
				let mut chain = Chain::new(info, Default::default(), skip, false).await;
				for n in 1..=8 {
					if n > 2 {
						chain.links[hop].server_transport.lose_groups();
					}
					chain.update(n).await;
					assert_eq!(chain.seen(), (1..=n).collect::<Vec<_>>(), "{case}");
				}
				assert_eq!(chain.links[hop].server_transport.resets().len(), 6, "{case}: resets");
				assert_eq!(chain.track.largest().unwrap().group, 1, "{case}: one group");
			}
		}
	}
}

/// A group reset every time it is served costs a bounded number of deliveries, then the reader
/// waits for the next group.
#[kio::test]
async fn a_newest_group_always_lost_is_given_up() {
	for direct in [false, true] {
		let mut chain = Chain::new(Default::default(), Default::default(), true, direct).await;
		chain.links[1].server_transport.cut_group(1, ALWAYS);
		let resets = |chain: &Chain| ALWAYS - chain.links[1].server_transport.cuts_left(1);
		chain.update(1).await;
		let given_up = resets(&chain);
		assert!((9..=27).contains(&given_up), "direct {direct}: {given_up} resets");
		for n in 2..=60 {
			chain.update(n).await;
		}
		assert_eq!(resets(&chain), given_up, "direct {direct}: asked again after giving up");
		assert!(chain.seen().is_empty());

		chain.producer.cut().unwrap();
		chain.update(61).await;
		assert_eq!(chain.seen(), [61], "direct {direct}");
	}
}

/// A reader holding superseded groups reaches back when it joins, but never yields a state twice.
#[kio::test]
async fn a_delayed_reader_never_goes_back() {
	let mut config = snapshot::consumer::Config::default();
	config.delay = Duration::from_secs(5);
	let info = track::Info::default().with_max_age(None);
	let mut chain = Chain::new(info, config, false, false).await;
	for n in 1..=12 {
		if n <= 4 {
			chain.producer.cut().unwrap();
		} else {
			chain.links[1].server_transport.lose_groups();
		}
		chain.update(n).await;
		assert_eq!(chain.seen(), (1..=n).collect::<Vec<_>>());
	}
}

/// A group lost far more often than one allowance of joins keeps being read again as it grows.
#[kio::test]
async fn a_long_lived_group_is_still_read_again() {
	for direct in [false, true] {
		let mut chain = Chain::new(Default::default(), Default::default(), true, direct).await;
		for n in 1..=150 {
			if n % 3 != 0 {
				chain.links[1].server_transport.lose_groups();
			}
			chain.update(n).await;
		}
		assert_eq!(chain.seen(), (1..=150).collect::<Vec<_>>(), "direct {direct}");
		let resets = chain.links[1].server_transport.resets().len();
		assert!(resets > 90, "direct {direct}: {resets} resets");
		assert_eq!(chain.track.largest().unwrap().group, 1, "direct {direct}");
	}
}

/// A reader holding superseded groups loses one while the group after it is still on its way:
/// joining again skips neither.
#[test]
fn a_delayed_reader_keeps_what_is_still_owed() {
	let info = track::Info::default()
		.with_timescale(Timescale::SECOND)
		.with_max_age(None);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast.create_track("state", info).unwrap();
	moq_net::fuzz::received(&track);
	let writer = track.requests();
	let put = |n: u64| {
		let payload = serde_json::to_vec(&json!({ "n": n })).unwrap();
		let at = Timestamp::new(n, Timescale::SECOND).unwrap();
		writer.create_group(Frame::new(at, payload)).unwrap()
	};
	let mut config = snapshot::consumer::Config::default();
	config.delay = Duration::from_secs(5);
	let mut reader = snapshot::Consumer::<Value>::new(track.consume(), config);
	let waiter = kio::Waiter::noop();
	let mut seen = Vec::new();
	let mut read = || {
		while let Poll::Ready(Ok(Some(state))) = reader.poll_next(&waiter) {
			seen.push(state.value["n"].as_u64().unwrap());
		}
		seen.clone()
	};
	let _second = put(2).finish().unwrap();
	let third = put(3);
	assert_eq!(read(), [2, 3]);
	let _fifth = put(5).finish().unwrap();
	third.abort();
	assert_eq!(read(), [2, 3], "group 4 is still owed");
	// The publisher delivers the lost group again, whose state was already read.
	let _third = put(3).finish().unwrap();
	let _fourth = put(4).finish().unwrap();
	assert_eq!(read(), [2, 3, 4, 5]);
}

/// The broadcast ends while its track reads on, so nothing can join it: the reader keeps the
/// subscription it has.
#[test]
fn an_ended_broadcast_leaves_the_track_reading() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	// Made on request, so the reader's handle predates the track and looks its name up each time.
	let mut requests = broadcast.requests();
	let handle = broadcast.consume().track("state").unwrap();
	let mut reader = snapshot::Consumer::<Value>::new(handle, Default::default());
	let Poll::Ready(Ok(request)) = requests.poll_requested_track(&kio::Waiter::noop()) else {
		panic!("the reader asked for the track")
	};
	let track = request.accept(track::Info::default());
	let mut producer = snapshot::Producer::<Value>::new(track.clone(), Default::default());
	let waiter = kio::Waiter::noop();
	let group = track
		.append_group(Frame::new(Timestamp::unscaled(0), br#"{"n":1}"#.as_slice()))
		.unwrap();
	assert!(matches!(reader.poll_next(&waiter), Poll::Ready(Ok(Some(_)))));
	broadcast.close();
	group.abort();
	assert!(reader.poll_next(&waiter).is_pending());
	producer.update(&json!({ "n": 2 }), Timestamp::unscaled(1)).unwrap();
	let Poll::Ready(Ok(Some(state))) = reader.poll_next(&waiter) else {
		panic!("the open track reads on")
	};
	assert_eq!(state.value, json!({ "n": 2 }));
}
