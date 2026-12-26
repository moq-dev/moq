#![cfg(feature = "async")]

//! A small seeded protocol state machine that keeps the cross-session operations together.
//! Each step uses a real lite-07 session, so announce, subscribe, auth, failover, rejoin, and
//! GOAWAY are checked in one sequence instead of multiplying every scenario by version.

use moq_net::{Error, Version, auth::Grant, goaway::Goaway, origin};
use std::num::NonZeroU64;
use std::time::Duration;

use crate::path_routes::DEBOUNCE;
use crate::support::Rng;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};
use crate::support::{AppendNext, Draining};

const TIMEOUT: Duration = Duration::from_secs(5);

fn origin(hop: u64) -> origin::Producer {
	let config = origin::Config::new(NonZeroU64::new(hop).unwrap());
	let (producer, driver) = origin::Producer::new(config);
	spawn(driver);
	producer
}

struct State {
	viewer: origin::Producer,
	publisher: origin::Producer,
	primary: Option<MockPair>,
	primary_route: origin::Route,
	backup_pair: MockPair,
	backup_route: origin::Route,
	backup_announced: bool,
	paths: Vec<origin::Route>,
	delivered: usize,
	failovers: usize,
	rejoins: usize,
	auths: usize,
}

impl State {
	async fn new() -> Self {
		let viewer = origin(1);
		let publisher = origin(2);
		let backup = origin(3);
		let first = publisher.route("room/primary", origin::RouteOptions::hidden()).unwrap();
		publish(&first, b"primary");
		first.announce().unwrap();
		// The backup uses a distinct identity and payload so the read below proves that
		// routing moved to the standby instead of serving the primary's cached frame.
		let second = backup.route("room/primary", origin::RouteOptions::hidden()).unwrap();
		publish(&second, b"backup");
		let version: Version = "moq-lite-07".parse().unwrap();
		let mut primary_opts = MockConnectOptions::new(version);
		primary_opts.server_publish = Some(publisher.consume());
		primary_opts.client_subscribe = Some(viewer.clone());
		primary_opts.cost = Some(1);
		let primary = connect_mock(primary_opts).await;
		let mut backup_opts = MockConnectOptions::new(version);
		backup_opts.server_publish = Some(backup.consume());
		backup_opts.client_subscribe = Some(viewer.clone());
		backup_opts.cost = Some(100);
		let backup_pair = connect_mock(backup_opts).await;
		backup_pair.client_transport.record_bidi_writes();
		Self {
			viewer,
			publisher,
			primary: Some(primary),
			primary_route: first.clone(),
			backup_pair,
			backup_route: second.clone(),
			backup_announced: false,
			paths: vec![first, second.clone()],
			delivered: 0,
			failovers: 0,
			rejoins: 0,
			auths: 0,
		}
	}

	async fn announce_and_subscribe(&mut self, _index: u64) {
		if self.primary.is_none() {
			return;
		}
		self.deliver("room/primary", b"primary").await;
		self.assert_resources();
	}

	async fn rejoin(&mut self, _index: u64) {
		if self.primary.is_some() {
			return;
		}
		let version: Version = "moq-lite-07".parse().unwrap();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(self.publisher.consume());
		opts.client_subscribe = Some(self.viewer.clone());
		self.primary = Some(connect_mock(opts).await);
		self.primary_route.announce().unwrap();
		self.deliver("room/primary", b"primary").await;
		self.assert_resources();
		self.rejoins += 1;
	}

	async fn authorize_backup(&mut self) {
		let grant = Grant::all();
		self.backup_pair.server.auth().authorize(&grant);
		assert!(
			self.backup_pair.server.auth().grant().peek().is_some(),
			"grant was not applied"
		);
		self.auths += 1;
	}

	async fn narrow_backup_and_restore(&mut self) {
		self.backup_pair.server.auth().authorize(&Grant::default());
		kio::clock::sleep(DEBOUNCE + Duration::from_millis(1)).await;
		assert!(
			self.viewer.consume().request("room/primary", None).await.is_err(),
			"a revoked backup grant still served media"
		);
		self.authorize_backup().await;
		kio::clock::sleep(DEBOUNCE + Duration::from_millis(1)).await;
		self.deliver("room/primary", b"backup").await;
	}

	fn announce_backup(&mut self) {
		if !self.backup_announced {
			self.backup_route.announce().unwrap();
			self.backup_announced = true;
		}
	}

	async fn failover(&mut self) {
		let Some(pair) = self.primary.take() else { return };
		let before = self.backup_pair.client_transport.bidi_writes(2).len();
		self.primary_route.withdraw();
		pair.server.goaway(Goaway::new()).unwrap();
		pair.server.abort(Error::Stream(moq_net::StreamError::Cancel));
		pair.client.abort(Error::Stream(moq_net::StreamError::Cancel));
		drop(pair);
		// A withdrawn route remains visible during the relay debounce so a quick
		// reconnect can reuse it. Advance the simulated clock past that boundary
		// before asking the viewer again.
		kio::clock::sleep(DEBOUNCE + Duration::from_millis(1)).await;
		self.deliver("room/primary", b"backup").await;
		if self.failovers == 0 {
			assert!(
				self.backup_pair.client_transport.bidi_writes(2).len() > before,
				"failover did not issue a SUBSCRIBE on the backup"
			);
		}
		self.assert_resources();
		self.failovers += 1;
	}

	async fn deliver(&mut self, path: &str, expected: &[u8]) {
		let consumer = self.viewer.consume();
		let mut routes = consumer.routes();
		kio::clock::timeout(TIMEOUT, async {
			loop {
				let event = routes.next().await.expect("route stream ended");
				if event.announce.prefix.as_str() == path && event.announce.route.available() {
					break;
				}
			}
		})
		.await
		.unwrap_or_else(|_| panic!("announce stalled: {path}"));
		let remote = kio::clock::timeout(TIMEOUT, consumer.request(path, None))
			.await
			.expect("request stalled")
			.expect("request refused");
		let mut sub = kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().subscribe(None))
			.await
			.expect("subscribe stalled")
			.expect("subscribe refused");
		let mut group = kio::clock::timeout(TIMEOUT, sub.recv_group())
			.await
			.expect("group stalled")
			.expect("track ended")
			.expect("group failed");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("frame stalled")
			.expect("group ended")
			.expect("frame failed");
		assert_eq!(frame.payload.as_ref(), expected, "delivered {path}");
		self.delivered += 1;
	}

	fn assert_resources(&self) {
		// A completed one-shot read must release its SUBSCRIBE stream. Keep a
		// single in-flight stream allowance for the driver's current poll.
		assert!(
			self.backup_pair.client_transport.open_bidis(2) <= 1,
			"SUBSCRIBE resource leaked"
		);
	}
}

fn publish(route: &origin::Route, payload: &[u8]) {
	let track = route
		.broadcast()
		.create_track("video", moq_net::track::Info::default())
		.unwrap();
	let group = track.append_next(payload).unwrap();
	group.finish().unwrap();
	let _ = track.finish().unwrap();
}

async fn run(seed: u64) {
	let mut rng = Rng(seed);
	let mut state = State::new().await;
	// Drive one complete lifecycle before the seeded suffix so every seed exercises
	// authorization, GOAWAY failover, and rejoin at least once.
	state.announce_and_subscribe(0).await;
	state.announce_backup();
	state.authorize_backup().await;
	state.failover().await;
	state.narrow_backup_and_restore().await;
	state.rejoin(0).await;
	state.failover().await;
	for step in 0..24 {
		match rng.pick(6) {
			0 => state.announce_and_subscribe(step).await,
			1 => state.authorize_backup().await,
			2 => state.failover().await,
			3 => state.rejoin(step).await,
			4 => state.announce_and_subscribe(step + 100).await,
			5 => {
				// Keep the backup eligible so a later primary withdrawal always tests failover.
				state.assert_resources();
			}
			_ => unreachable!(),
		}
	}
	assert!(state.paths.len() >= 2);
	assert!(state.delivered > 0, "the state machine delivered no media");
	assert!(state.failovers >= 2, "the state machine never failed over twice");
	assert!(state.rejoins >= 1, "the state machine never rejoined");
	assert!(state.auths >= 1, "the state machine never authorized a peer");
	state.assert_resources();
}

/// Keep the latest IETF draft's externally visible session operations together. The
/// consolidation retains separate legacy-wire tests, while this matrix checks one real
/// Draft-23 session for publish, subscribe, fetch, GOAWAY, stream error, and cancel.
#[kio::test]
async fn draft23_session_behavior_matrix() {
	let publisher = origin(1);
	let viewer = origin(2);
	let route = publisher.route("matrix", origin::RouteOptions::hidden()).unwrap();
	let track = route
		.broadcast()
		.create_track("video", moq_net::track::Info::default())
		.unwrap();
	let group = track.append_next(b"matrix").unwrap();
	let group_start = group.start;
	group.finish().unwrap();
	let _finished = track.finish().unwrap();
	route.announce().unwrap();

	let mut options = MockConnectOptions::new("moq-transport-23".parse().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(viewer.clone());
	let pair = connect_mock(options).await;
	let consumer = viewer.consume();
	let remote = kio::clock::timeout(TIMEOUT, consumer.follow("matrix", None).unwrap().available())
		.await
		.expect("publish discovery stalled")
		.expect("publish route failed")
		.unwrap();

	// Fetch the finished group before subscribing, while the viewer cache is cold.
	let mut fetched = remote
		.track("video")
		.unwrap()
		.fetch_group(group_start, None)
		.await
		.unwrap();
	assert_eq!(fetched.read_frame().await.unwrap().unwrap().payload.as_ref(), b"matrix");

	// Subscribe and verify the published object.
	let mut subscribed = remote.track("video").unwrap().subscribe(None).await.unwrap();
	let mut received = subscribed.recv_group().await.unwrap().unwrap();
	assert_eq!(
		received.read_frame().await.unwrap().unwrap().payload.as_ref(),
		b"matrix"
	);

	// An unknown broadcast is a request error, while the session remains usable.
	assert!(consumer.request("missing", None).await.is_err());

	// GOAWAY is a session control operation and does not panic the peer.
	pair.server.goaway(Goaway::new()).unwrap();
	pair.client.draining().recv().await.expect("client missed GOAWAY");

	// A client cancellation is delivered as a stream error on a live subscription.
	let live = publisher.route("cancel", origin::RouteOptions::hidden()).unwrap();
	let live_track = live
		.broadcast()
		.create_track("video", moq_net::track::Info::default())
		.unwrap();
	live.announce().unwrap();
	let live_remote = consumer
		.follow("cancel", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let live_sub = live_remote.track("video").unwrap().subscribe(None).await.unwrap();
	drop(live_sub);
	kio::clock::timeout(TIMEOUT, crate::support::unwanted(live_track.demand()))
		.await
		.expect("subscription cancellation stalled")
		.expect("subscription cancellation failed");
	drop(live_track);
}

#[test]
fn seeded_lite07_protocol_state_machine() {
	for seed in [0x6d6f71, 0x13982, 0xfeed_cafe] {
		kio::clock::sim::run_seeded(seed, run(seed));
	}
}
