//! A track read through a relay over links that lose its streams.

use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn, subscribed};
use moq_net::{Timescale, origin, track};

/// More resets than any bounded reader reaches.
pub const ALWAYS: usize = 1_000_000;

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// A track timed in seconds, published to a relay that a reader follows it through.
pub struct Relayed {
	pub track: track::Producer,
	/// The track as the reader names it.
	pub remote: track::Consumer,
	/// The publisher's session to the relay, then the relay's to the reader. The server sends.
	pub links: Vec<MockPair>,
	_hold: ([origin::Producer; 3], origin::Route),
}

impl Relayed {
	/// The reader reaches the track `direct`ly off its session or through its own origin.
	pub async fn new(info: track::Info, direct: bool) -> Self {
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
		Self {
			track,
			remote: remote.track("state").unwrap(),
			links,
			_hold: (origins, route),
		}
	}

	/// Wait for a subscription to reach the publisher.
	pub async fn subscribed(&self) {
		subscribed(&self.track).await;
	}
}
