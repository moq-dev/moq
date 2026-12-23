#![cfg(feature = "async")]

//! The settings `doc/lib` gives for an app that wants every message of a raw track, such as
//! chat: an unlimited publisher `max_age`, a subscription from time 0, and ordered reads.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::origin::{Consumer, Producer, RouteOptions};
use moq_net::track::{Info, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version};

use crate::support;
use crate::support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);
const MESSAGES: u64 = 10;
/// The first message's time or key.
const FIRST: u64 = 1_000;

fn origin(hop: u64) -> Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = Producer::new(config);
	support::harness::spawn(driver);
	producer
}

async fn connect(version: Version, publish: Consumer, subscribe: &Producer) -> support::harness::MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(publish);
	options.client_subscribe = Some(subscribe.clone());
	connect_mock(options).await
}

/// Publish [`MESSAGES`] groups 1 ms apart, then finish. Returns the keys an ordered subscriber
/// read, which joined before the first message, or after the last one when `late`.
async fn round(version: Version, relay: bool, late: bool, info: Info, subscription: Subscription) -> Vec<u64> {
	let publisher = origin(1);
	let route = publisher.route("chat", RouteOptions::hidden()).unwrap();
	// A timed track's messages carry a clock, so none of them starts at time 0.
	let at = match info.timescale {
		Some(_) => |key| Timestamp::from_millis(FIRST + key).unwrap(),
		None => |key| Timestamp::unscaled(FIRST + key),
	};
	let track = route.broadcast().create_track("messages", info).unwrap();
	route.announce().unwrap();

	let middle = origin(2);
	let subscriber = origin(3);
	let mut pairs = Vec::new();
	if relay {
		pairs.push(connect(version, publisher.consume(), &middle).await);
		pairs.push(connect(version, middle.consume(), &subscriber).await);
	} else {
		pairs.push(connect(version, publisher.consume(), &subscriber).await);
	}

	let write = async |keys: std::ops::Range<u64>| {
		for key in keys {
			let group = track.append_group(Frame::new(at(key), &b"message"[..])).unwrap();
			group.finish().unwrap();
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
	};

	if late {
		write(0..MESSAGES).await;
	}
	let reader = kio::clock::sim::spawn(async move {
		let mut follow = subscriber.consume().follow("chat", None).unwrap();
		let broadcast = follow.available().await.expect("the route went away").unwrap();
		let mut messages = broadcast
			.track("messages")
			.unwrap()
			.subscribe(subscription)
			.await
			.unwrap()
			.ordered();
		let mut keys = Vec::new();
		while let Some(group) = messages.next_group().await.unwrap() {
			keys.push(group.start);
		}
		keys
	});
	kio::clock::timeout(TIMEOUT, support::harness::subscribed(&track))
		.await
		.unwrap_or_else(|_| panic!("{version} relay={relay} late={late}: never subscribed"));
	kio::clock::sleep(Duration::from_millis(10)).await;
	if !late {
		write(0..MESSAGES).await;
	}
	let _finished = track.finish().unwrap();

	let keys = kio::clock::timeout(TIMEOUT, reader)
		.await
		.unwrap_or_else(|_| panic!("{version} relay={relay} late={late}: reader hung"))
		.unwrap();
	drop((pairs, route, publisher, middle));
	keys
}

#[kio::test]
async fn every_message_takes_both_sides() {
	let every: Vec<u64> = (FIRST..FIRST + MESSAGES).collect();
	let newest = vec![FIRST + MESSAGES - 1];
	let history = || Subscription::from(Start::Time(0));
	let mut failures = Vec::new();
	for version in support::every_version() {
		for relay in [false, true] {
			for timescale in [None, Some(Timescale::MILLI)] {
				let live = Info::default().with_timescale(timescale);
				let unlimited = live.clone().with_max_age(None);
				let mut check = |case: &str, got: Vec<u64>, want: &[u64]| {
					if got != want {
						failures.push(format!("{version} relay={relay} {timescale:?} {case}: {got:?}"));
					}
				};
				for late in [false, true] {
					let got = round(version, relay, late, unlimited.clone(), history()).await;
					// Lite01/02 can't ask for history, so a late join starts at the newest message.
					let want = match late && !support::carries_ranges(version) {
						true => &newest,
						false => &every,
					};
					check(&format!("both sides, late={late}"), got, want);
				}
				let got = round(version, relay, true, unlimited, Subscription::default()).await;
				check("publisher only", got, &newest);
				// moq-transport carries no publisher max age.
				if version.is_lite() {
					let got = round(version, relay, true, live, history()).await;
					check("subscriber only", got, &newest);
				}
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
}
