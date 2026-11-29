//! A replaced broadcast restarts announce consumers across relays, end to end over
//! real sessions, while the subscriptions already on it stay.
//!
//! On moq-lite-07 the restart travels as ANNOUNCE_RESTART, carrying the new identity;
//! older versions and moq-transport carry no identity, so it travels as an end and a
//! fresh start, which the receiving relay mints a new identity for. Either way a downstream relay
//! retires its copy of the old source, so a new subscriber never sees the old
//! identity's cached groups.

use crate::support;
use support::AppendNext;

use std::{cell::RefCell, rc::Rc, time::Duration};

use moq_net::{Identity, Timestamp, Version, announce, broadcast, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

const TEST_TIMEOUT: Duration = Duration::from_secs(60);

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Have `to` pull everything `from` publishes.
async fn link(version: Version, from: &origin::Producer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	connect_mock(options).await
}

/// Let every task settle, past the update hold. Time is paused, so this returns once
/// the runtime is idle.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(500)).await;
}

/// The next announce event, failing on a hang.
async fn next_event(announced: &mut origin::Routes) -> origin::RouteEvent {
	kio::clock::timeout(Duration::from_secs(10), announced.next())
		.await
		.expect("announce hung")
		.expect("announce ended")
}

/// Expect the restart of `prefix` onto another identity, as `version` carries it: one restart
/// on lite-07, an end then a start elsewhere.
async fn expect_restart(version: Version, announced: &mut origin::Routes, prefix: &str) {
	expect_replaced(
		version,
		announced,
		prefix,
		version == "moq-lite-07-wip".parse().unwrap(),
	)
	.await
}

/// Expect the restart of `prefix` as one restart when the wire replaced the identity in
/// place, so the path was never absent, or as an end then a start.
async fn expect_replaced(version: Version, announced: &mut origin::Routes, prefix: &str, restarts: bool) {
	match next_event(announced).await {
		origin::RouteEvent {
			kind: origin::RouteKind::Restart,
			announce,
			..
		} if restarts => assert_eq!(announce.prefix.as_str(), prefix),
		origin::RouteEvent {
			kind: origin::RouteKind::End,
			announce,
			..
		} if !restarts => {
			assert_eq!(announce.prefix.as_str(), prefix);
			match next_event(announced).await {
				origin::RouteEvent {
					kind: origin::RouteKind::Start,
					announce,
					..
				} => assert_eq!(announce.prefix.as_str(), prefix),
				other => panic!("{version}: expected the start, got {other:?}"),
			}
		}
		other => panic!("{version}: expected a restart of {prefix}, got {other:?}"),
	}
}

/// Nothing more arrives, past the update hold.
async fn quiet(version: Version, announced: &mut origin::Routes) {
	if let Ok(event) = kio::clock::timeout(Duration::from_secs(1), announced.next()).await {
		panic!("{version}: expected nothing more, got {event:?}");
	}
}

/// Write the next group of one frame tagged `tag`, starting at its key in milliseconds.
fn write(track: &track::Producer, tag: &str) {
	let mut group = track.append_next().unwrap();
	let start = Timestamp::from_millis(group.start).unwrap();
	group.write_frame(start, tag.as_bytes().to_vec()).unwrap();
	group.finish().unwrap();
}

/// The next frame a subscription delivers, as text.
async fn read(subscription: &mut track::Subscriber) -> String {
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group())
		.await
		.expect("subscription hung")
		.unwrap()
		.expect("subscription ended");
	let frame = group.read_frame().await.unwrap().expect("a frame");
	String::from_utf8(frame.payload.to_vec()).unwrap()
}

async fn subscribe(origin: &origin::Producer, path: &str) -> (broadcast::Consumer, track::Subscriber) {
	let broadcast = origin.consume().request(path, None).await.unwrap();
	let subscription = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	(broadcast, subscription)
}

/// `P -> R -> V`, where a publisher at `P` under another identity restarts while the old one
/// lingers: `V` restarts the path, its old subscription keeps the old identity, and a
/// re-request reaches the new one without any of the old identity's cached groups.
async fn relay_chain(version: &str) {
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let _upstream = link(version, &publisher, &relay).await;
	let _downstream = link(version, &relay, &viewer).await;

	let old = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let old_track = old.broadcast().create_track("video", timed()).unwrap();
	let mut announced = viewer.consume().routes();
	match next_event(&mut announced).await {
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce,
			..
		} => assert_eq!(announce.prefix.as_str(), "live"),
		other => panic!("{version}: expected the route, got {other:?}"),
	}

	let (stale, mut sticky) = subscribe(&viewer, "live").await;
	for group in 0..3 {
		write(&old_track, &format!("old:{group}"));
		assert_eq!(read(&mut sticky).await, format!("old:{group}"), "{version}");
	}

	// The publisher restarts under another identity, its old session still open.
	let new = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let new_track = new.broadcast().create_track("video", timed()).unwrap();
	expect_restart(version, &mut announced, "live").await;

	// The old subscription stays on the old identity.
	write(&old_track, "old:3");
	assert_eq!(read(&mut sticky).await, "old:3", "{version}");

	// A re-request reaches the new identity, never a group cached from the old one.
	let (fresh, mut subscription) = subscribe(&viewer, "live").await;
	assert!(!fresh.is_clone(&stale), "{version}: joined the replaced broadcast");
	write(&new_track, "new:0");
	assert_eq!(read(&mut subscription).await, "new:0", "{version}");
}

macro_rules! relay_chain_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			#[kio::test]
			async fn $name() {
				kio::clock::timeout(TEST_TIMEOUT, relay_chain($version))
					.await
					.expect("timed out");
			}
		)*
	};
}

relay_chain_tests! {
	relay_chain_lite06: "moq-lite-06",
	relay_chain_lite07: "moq-lite-07-wip",
	relay_chain_ietf18: "moq-transport-18",
	relay_chain_ietf22: "moq-transport-22",
}

/// A worker claiming `pool` under its own identity, `worker-<hop>`, answering each request
/// with an output whose `video` track carries the worker's name. The claim is a peer's, landed through
/// the `fuzz` module as a session lands it, so its answers carry no exact route.
struct Worker {
	origin: origin::Producer,
	_claim: Rc<origin::Claim>,
	_outputs: Rc<RefCell<Vec<(broadcast::Producer, track::Producer)>>>,
}

impl Worker {
	fn new(hop: u64) -> Self {
		let origin = produce_origin(hop);
		let claim = Rc::new(
			moq_net::fuzz::requests_route(
				&origin,
				moq_net::Path::from_static("pool"),
				moq_net::fuzz::route_info([], 0, Some((format!("worker-{hop}").parse().unwrap(), 0))),
			)
			.unwrap(),
		);
		let outputs = Rc::new(RefCell::new(Vec::new()));
		let (handler, served) = (claim.clone(), outputs.clone());
		drop(kio::clock::sim::spawn(async move {
			while let Some(request) = handler.requested().await {
				let output = broadcast::Info::new().produce();
				let track = output.create_track("video", timed()).unwrap();
				write(&track, &format!("{hop}"));
				request.serve(&output);
				served.borrow_mut().push((output, track));
			}
		}));
		Self {
			origin,
			_claim: claim,
			_outputs: outputs,
		}
	}
}

/// Workers `10` and `11` claim `pool` behind `U -> D`, each under its own identity, and
/// lite-07 routes each claim to its own origin node. Only the first hop selects the
/// origin, by a rendezvous hash of the path and the origin's identity that every node
/// computes alike, so `D` spreads the pool's paths over the workers exactly as `U` does
/// and names the chosen origin on every request it forwards. Worker `12` joining takes
/// over only the paths it wins, at both.
async fn prefix_pool(version: &str) {
	let version: Version = version.parse().unwrap();
	let upstream = produce_origin(2);
	let downstream = produce_origin(3);
	let _down = link(version, &upstream, &downstream).await;
	let workers: Vec<Worker> = [10, 11, 12].into_iter().map(Worker::new).collect();
	let mut links = Vec::new();
	for worker in &workers[..2] {
		links.push(link(version, &worker.origin, &upstream).await);
	}
	settle().await;

	// `D`'s route for `pool` names one of the workers.
	let advertised = |announce: announce::Announce| {
		assert_eq!(announce.prefix.as_str(), "pool");
		let identity = announce.route.identity().clone();
		assert!(identity.as_str().starts_with("worker-"), "{identity:?}");
	};
	let mut announced = downstream.consume().routes();
	match next_event(&mut announced).await {
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce,
			..
		} => advertised(announce),
		other => panic!("{version}: expected the pool, got {other:?}"),
	}

	// The worker serving `path` at `U`, which `D` must agree on.
	let served = async |path: &str| {
		let (_broadcast, mut subscription) = subscribe(&upstream, path).await;
		let at_upstream = read(&mut subscription).await;
		let (_broadcast, mut subscription) = subscribe(&downstream, path).await;
		assert_eq!(read(&mut subscription).await, at_upstream, "{version}: {path} at D");
		at_upstream
	};

	let paths = ["pool/job-0", "pool/job-1", "pool/job-2", "pool/job-3"];
	let mut before = Vec::new();
	for path in paths {
		let worker = served(path).await;
		assert!(
			["10", "11"].contains(&worker.as_str()),
			"{version}: {path} served by {worker}"
		);
		before.push(worker);
	}

	links.push(link(version, &workers[2].origin, &upstream).await);
	settle().await;
	while let Ok(Some(event)) = kio::clock::timeout(Duration::from_secs(1), announced.next()).await {
		match event {
			origin::RouteEvent {
				kind: origin::RouteKind::Restart,
				announce,
				..
			} => advertised(announce),
			other => panic!("{version}: expected a restart at most, got {other:?}"),
		}
	}

	for (path, before) in paths.into_iter().zip(before) {
		let worker = served(path).await;
		assert!(
			worker == before || worker == "12",
			"{version}: {path} moved from {before} to {worker}, not to the joining worker"
		);
	}
}

#[kio::test]
async fn prefix_pool_lite07() {
	kio::clock::timeout(TEST_TIMEOUT, prefix_pool("moq-lite-07-wip"))
		.await
		.expect("timed out");
}

/// A claim at `live` whose handler answers each request with a fresh output, kept so
/// the test can write into it: `outputs[n]` answered the `n`th request. Only a peer's
/// claim moves to another identity or re-prices in place, so it lands through the
/// `fuzz` module as a session lands it.
struct Claim {
	dynamic: Rc<origin::Claim>,
	outputs: Rc<RefCell<Vec<(broadcast::Producer, track::Producer)>>>,
	/// The price the claim advertises, kept across an identity move.
	cost: std::cell::Cell<u64>,
}

impl Claim {
	fn new(origin: &origin::Producer, identity: Option<Identity>) -> Self {
		let route = moq_net::fuzz::route_info([], 0, identity.map(|identity| (identity, 0)));
		let dynamic =
			Rc::new(moq_net::fuzz::requests_route(origin, moq_net::Path::from_static("live"), route).unwrap());
		let outputs = Rc::new(RefCell::new(Vec::new()));
		let (handler, served) = (dynamic.clone(), outputs.clone());
		drop(kio::clock::sim::spawn(async move {
			while let Some(request) = handler.requested().await {
				let output = broadcast::Info::new().produce();
				let track = output.create_track("video", timed()).unwrap();
				request.serve(&output);
				served.borrow_mut().push((output, track));
			}
		}));
		Self {
			dynamic,
			outputs,
			cost: Default::default(),
		}
	}

	/// Write `tag` into the output that answered the `n`th request.
	fn write(&self, n: usize, tag: &str) {
		write(&self.outputs.borrow()[n].1, tag);
	}

	fn answered(&self) -> usize {
		self.outputs.borrow().len()
	}

	/// Move the claim to `identity` in place, keeping the rest of its route.
	fn update_identity(&self, identity: Identity) {
		let route = moq_net::fuzz::route_info([], self.cost.get(), Some((identity, 0)));
		moq_net::fuzz::update_route(&self.dynamic, route).unwrap();
	}

	/// Re-price the claim in place, keeping its identity.
	fn update_cost(&self, cost: u64) {
		self.cost.set(cost);
		let route = moq_net::fuzz::route_info([], cost, None);
		moq_net::fuzz::update_route(&self.dynamic, route).unwrap();
	}
}

/// `P -> R -> V`, where `P` claims `live` under `from` and updates the claim in place.
/// A re-price keeps every handle. Moving to `to` restarts `V`, the subscription already
/// open stays on the old answer, and a re-request asks the handler again and reads none
/// of the old answer's cached groups.
async fn dynamic_identity(version: &str, from: Option<Identity>, to: Identity) {
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let _upstream = link(version, &publisher, &relay).await;
	let _downstream = link(version, &relay, &viewer).await;

	let claim = Claim::new(&publisher, from.clone());
	let mut announced = viewer.consume().routes();
	match next_event(&mut announced).await {
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce,
			..
		} => assert_eq!(announce.prefix.as_str(), "live"),
		other => panic!("{version}: expected the claim, got {other:?}"),
	}

	let (stale, mut sticky) = subscribe(&viewer, "live/cam").await;
	claim.write(0, "old:0");
	assert_eq!(read(&mut sticky).await, "old:0", "{version}");

	// A re-price is an update at most: every handle survives.
	claim.update_cost(5);
	while let Ok(event) = kio::clock::timeout(Duration::from_secs(1), announced.next()).await {
		assert!(
			matches!(
				event,
				Some(origin::RouteEvent {
					kind: origin::RouteKind::Update,
					..
				})
			),
			"{version}: a re-price delivered {event:?}"
		);
	}
	claim.write(0, "old:1");
	assert_eq!(read(&mut sticky).await, "old:1", "{version}");
	let (same, _) = subscribe(&viewer, "live/cam").await;
	assert!(same.is_clone(&stale), "{version}: a re-price replaced the broadcast");
	assert_eq!(claim.answered(), 1, "{version}: a re-price asked the handler again");

	// Another identity is another stream downstream. lite-07 restarts it in place; the
	// other wires end it and start a fresh one.
	let in_place = version == "moq-lite-07-wip".parse().unwrap();
	claim.update_identity(to.clone());
	expect_replaced(version, &mut announced, "live", in_place).await;

	// The subscription already open stays on the old answer.
	claim.write(0, "old:2");
	assert_eq!(read(&mut sticky).await, "old:2", "{version}");

	// A re-request asks the handler again and never reads the old answer.
	let (fresh, mut subscription) = subscribe(&viewer, "live/cam").await;
	assert!(!fresh.is_clone(&stale), "{version}: joined the old identity's copy");
	assert_eq!(claim.answered(), 2, "{version}: the old answer was served again");
	// Only lite-07 carries the identity.
	if in_place {
		assert_eq!(
			fresh.info().identity,
			Some(to),
			"{version}: resolved under the old identity"
		);
	}
	claim.write(1, "new:0");
	assert_eq!(read(&mut subscription).await, "new:0", "{version}");

	// The sticky subscription's path resolving through the new route is the restart
	// already delivered, not another.
	quiet(version, &mut announced).await;
}

/// The identity the claim starts at, and another one it moves to.
fn identities() -> (Identity, Identity) {
	(
		"01900000-0000-7000-8000-000000000001".parse().unwrap(),
		"01900000-0000-7000-8000-000000000002".parse().unwrap(),
	)
}

macro_rules! dynamic_identity_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			#[kio::test]
			async fn $name() {
				let (a, b) = identities();
				for from in [Some(a), None] {
					kio::clock::timeout(TEST_TIMEOUT, dynamic_identity($version, from, b.clone()))
						.await
						.expect("timed out");
				}
			}
		)*
	};
}

dynamic_identity_tests! {
	dynamic_identity_lite06: "moq-lite-06",
	dynamic_identity_lite07: "moq-lite-07-wip",
	dynamic_identity_ietf18: "moq-transport-18",
	dynamic_identity_ietf22: "moq-transport-22",
}

/// A held track must not fill an old identity's cache from its replacement.
async fn retired_fetch(version: &str, explicit: bool) {
	let waits = version == "moq-lite-07-wip";
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let viewer = produce_origin(2);
	let _session = link(version, &publisher, &viewer).await;
	let (a, b) = identities();
	let old_route = if explicit {
		origin::RouteOptions::default().with_identity(a, 0)
	} else {
		origin::RouteOptions::default()
	};
	let new_route = if explicit {
		origin::RouteOptions::default().with_identity(b, 0)
	} else {
		origin::RouteOptions::default()
	};
	let old = publisher.route("live", old_route).unwrap();
	let old_track = old.broadcast().create_track("video", timed()).unwrap();
	let mut announced = viewer.consume().routes();
	assert!(matches!(
		next_event(&mut announced).await,
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			..
		}
	));
	let (held, mut subscription) = subscribe(&viewer, "live").await;
	let track = held.track("video").unwrap();
	write(&old_track, "old:0");
	assert_eq!(read(&mut subscription).await, "old:0");

	let replacement = publisher.route("live", new_route).unwrap();
	let replacement_track = replacement.broadcast().create_track("video", timed()).unwrap();
	let _late = replacement
		.broadcast()
		.create_track("late", Some(track::Info::default().with_priority(17)))
		.unwrap();
	write(&replacement_track, "new:0");
	write(&replacement_track, "new:1");
	expect_restart(version, &mut announced, "live").await;

	// A lite-07 handle, pinned to the old identity, waits past its live edge for the old group, as
	// any SUBSCRIBE does; an older FETCH is refused. Neither reads the replacement's.
	let mut fetched = std::pin::pin!(track.fetch_group(1, None));
	if !waits {
		assert!(
			fetched.as_mut().await.is_err(),
			"{version}: retired handle fetched replacement content"
		);
	}
	let mut cached = track.fetch_group(0, None).await.expect("old cache stays readable");
	assert_eq!(cached.read_frame().await.unwrap().unwrap().payload.as_ref(), b"old:0");
	write(&old_track, "old:1");
	assert_eq!(read(&mut subscription).await, "old:1");
	if waits {
		let mut fetched = fetched.await.expect("the old group arrives");
		assert_eq!(
			fetched.read_frame().await.unwrap().unwrap().payload.as_ref(),
			b"old:1",
			"{version}: retired handle fetched replacement content"
		);
	}
	if let Ok(late) = held.track("late")
		&& let Ok(info) = late.info().await
	{
		assert_ne!(info.priority, 17, "{version}: late track resolved replacement");
	}
	// A held query keeps reading the retired identity; a bare handle would not.
	let _reading = track.info();
	drop(subscription);
	settle().await;
	let resumed = track.subscribe(None).await;
	settle().await;
	assert!(
		replacement_track.subscription().is_none(),
		"{version}: resubscribed to replacement"
	);
	drop(resumed);
	let mut cached = track
		.fetch_group(0, None)
		.await
		.expect("old cache survives resubscribe refusal");
	assert_eq!(cached.read_frame().await.unwrap().unwrap().payload.as_ref(), b"old:0");
}

macro_rules! retired_fetch_tests {
	($($name:ident: $version:literal,)*) => { $(
		#[kio::test]
		async fn $name() {
			kio::clock::timeout(TEST_TIMEOUT, retired_fetch($version, false)).await.expect("timed out");
		}
	)* };
}

retired_fetch_tests! {
	retired_fetch_lite05: "moq-lite-05",
	retired_fetch_lite06: "moq-lite-06",
	retired_fetch_lite07: "moq-lite-07-wip",
	retired_fetch_ietf18: "moq-transport-18",
	retired_fetch_ietf22: "moq-transport-22",
}

/// A SUBSCRIBE on a wire without identities names none, so until the publisher answers it,
/// it may have resolved whichever identity won the path. Unanswered when its stream is
/// replaced, it is refused, even if the publisher had resolved it on the old one, rather than
/// risk filling the old stream from the replacement. lite-07 pins the identity, so its
/// SUBSCRIBE reads the old stream it named.
async fn unanswered_takeover(version: &str) {
	let version: Version = version.parse().unwrap();
	let publisher = produce_origin(1);
	let viewer = produce_origin(2);
	let _session = link(version, &publisher, &viewer).await;
	let old = publisher.route("live", origin::RouteOptions::default()).unwrap();
	// Quiet, so the publisher has nothing to answer the SUBSCRIBE with yet.
	let old_track = old.broadcast().create_track("video", timed()).unwrap();
	let mut announced = viewer.consume().routes();
	assert!(matches!(
		next_event(&mut announced).await,
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			..
		}
	));
	let (_held, mut subscription) = subscribe(&viewer, "live").await;
	settle().await;
	assert!(
		old_track.subscription().is_some(),
		"{version}: the SUBSCRIBE reached the old identity"
	);

	let replacement = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let replacement_track = replacement.broadcast().create_track("video", timed()).unwrap();
	write(&replacement_track, "new:0");
	expect_restart(version, &mut announced, "live").await;
	write(&old_track, "old:0");

	let next = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group())
		.await
		.expect("subscription hung");
	match next {
		Err(err) => assert!(matches!(err, moq_net::Error::Unroutable), "{version}: {err}"),
		Ok(group) => panic!(
			"{version}: the replaced identity's SUBSCRIBE went on: {:?}",
			group.map(|group| group.start)
		),
	}
}

macro_rules! unanswered_takeover_tests {
	($($name:ident: $version:literal,)*) => { $(
		#[kio::test]
		async fn $name() {
			kio::clock::timeout(TEST_TIMEOUT, unanswered_takeover($version)).await.expect("timed out");
		}
	)* };
}

// moq-transport answers a SUBSCRIBE at once, before any group, and its subscriber already
// waits for that answer.
unanswered_takeover_tests! {
	unanswered_takeover_lite05: "moq-lite-05",
	unanswered_takeover_lite06: "moq-lite-06",
}

#[kio::test]
async fn retired_fetch_explicit_identity_control() {
	kio::clock::timeout(TEST_TIMEOUT, retired_fetch("moq-lite-07-wip", true))
		.await
		.expect("timed out");
}

#[kio::test]
async fn withdrawal_refuses_new_fetches_but_keeps_open_reads() {
	for version in ["moq-lite-05", "moq-lite-06", "moq-lite-07-wip", "moq-transport-22"] {
		let version: Version = version.parse().unwrap();
		let publisher = produce_origin(1);
		let viewer = produce_origin(2);
		let _session = link(version, &publisher, &viewer).await;
		let source = publisher.route("live", origin::RouteOptions::default()).unwrap();
		let produced = source.broadcast().create_track("video", timed()).unwrap();
		let mut announced = viewer.consume().routes();
		assert!(matches!(
			next_event(&mut announced).await,
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				..
			}
		));
		let (held, mut subscription) = subscribe(&viewer, "live").await;
		let track = held.track("video").unwrap();
		write(&produced, "old:0");
		assert_eq!(read(&mut subscription).await, "old:0");
		source.withdraw();
		assert!(matches!(
			next_event(&mut announced).await,
			origin::RouteEvent {
				kind: origin::RouteKind::End,
				..
			}
		));
		assert!(track.fetch_group(1, None).await.is_err(), "{version}");
		write(&produced, "old:1");
		assert_eq!(read(&mut subscription).await, "old:1");
	}
}

#[kio::test]
async fn a_more_specific_source_cannot_fill_a_held_covering_track() {
	for name in ["moq-lite-05", "moq-lite-06", "moq-lite-07-wip", "moq-transport-22"] {
		let version: Version = name.parse().unwrap();
		let publisher = produce_origin(1);
		let viewer = produce_origin(2);
		let _session = link(version, &publisher, &viewer).await;
		let old = Claim::new(&publisher, None);
		let mut announced = viewer.consume().routes();
		assert!(matches!(
			next_event(&mut announced).await,
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				..
			}
		));
		let (held, mut subscription) = subscribe(&viewer, "live/job").await;
		let track = held.track("video").unwrap();
		old.write(0, "old:0");
		assert_eq!(read(&mut subscription).await, "old:0");
		let replacement = publisher.route("live/job", origin::RouteOptions::default()).unwrap();
		let replacement_track = replacement.broadcast().create_track("video", timed()).unwrap();
		write(&replacement_track, "new:0");
		write(&replacement_track, "new:1");
		assert!(matches!(
			next_event(&mut announced).await,
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				..
			}
		));
		// On lite-07 the held handle waits past its live edge for its own group, as any
		// SUBSCRIBE does; an older FETCH is refused. Neither reads the replacement's.
		let lite07 = name == "moq-lite-07-wip";
		let mut fetched = std::pin::pin!(track.fetch_group(1, None));
		if !lite07 {
			assert!(
				fetched.as_mut().await.is_err(),
				"{version}: covering handle fetched replacement"
			);
		}
		old.write(0, "old:1");
		assert_eq!(read(&mut subscription).await, "old:1");
		if lite07 {
			let mut fetched = fetched.await.expect("the held group arrives");
			assert_eq!(
				fetched.read_frame().await.unwrap().unwrap().payload.as_ref(),
				b"old:1",
				"{version}: covering handle fetched replacement"
			);
		}
	}
}

/// A worker claiming `pool` through the public API: each request is answered with its own
/// exact route, which carries the claim's identity until it ends, and `outputs[path]`
/// holds the latest.
struct Pool {
	_claim: Rc<origin::Claim>,
	outputs: Rc<RefCell<std::collections::HashMap<String, (origin::Route, track::Producer)>>>,
	answered: Rc<RefCell<usize>>,
}

impl Pool {
	fn new(origin: &origin::Producer) -> Self {
		let claim = Rc::new(origin.claim("pool", origin::RouteOptions::default()).unwrap());
		let outputs = Rc::new(RefCell::new(std::collections::HashMap::new()));
		let answered = Rc::new(RefCell::new(0));
		let (handler, served, count) = (claim.clone(), outputs.clone(), answered.clone());
		drop(kio::clock::sim::spawn(async move {
			while let Some(request) = handler.requested().await {
				let path = request.path().to_string();
				let output = request.route(origin::RouteOptions::hidden()).unwrap();
				let track = output.broadcast().create_track("video", timed()).unwrap();
				output.announce().unwrap();
				served.borrow_mut().insert(path, (output, track));
				*count.borrow_mut() += 1;
			}
		}));
		Self {
			_claim: claim,
			outputs,
			answered,
		}
	}

	fn write(&self, path: &str, tag: &str) {
		write(&self.outputs.borrow()[path].1, tag);
	}

	/// End the output at `path`, as a worker does when it restarts that job.
	fn close(&self, path: &str) {
		self.outputs.borrow()[path].0.broadcast().close();
	}
}

/// Subscribe to `path` through the claim. On moq-lite-07 the answer's exact route carries
/// the claim's identity, so the first subscription continues on it. Older wires and
/// moq-transport mint an identity per announcement, so the answer is another broadcast that
/// resets the first subscription: wake the worker first and subscribe through the exact
/// route.
async fn claimed(version: Version, origin: &origin::Producer, path: &str) -> (broadcast::Consumer, track::Subscriber) {
	if version != "moq-lite-07-wip".parse().unwrap() {
		let cold = origin.consume().request(path, None).await.unwrap();
		drop(cold.track("video").unwrap().subscribe(None).await);
		settle().await;
	}
	subscribe(origin, path).await
}

/// `W -> R -> E`, where worker `W` claims `pool` and restarts the output at `pool/p`
/// within the cache window. A returning reader at the edge gets the new output from its
/// first group, never a group cached from the old one, while `pool/q` keeps its reader.
async fn claim_restart(version: &str) {
	let version: Version = version.parse().unwrap();
	let worker = produce_origin(1);
	let relay = produce_origin(2);
	let edge = produce_origin(3);
	let _upstream = link(version, &worker, &relay).await;
	let _downstream = link(version, &relay, &edge).await;
	let pool = Pool::new(&worker);
	settle().await;

	let (_sibling, mut sibling) = claimed(version, &edge, "pool/q").await;
	pool.write("pool/q", "q:0");
	assert_eq!(read(&mut sibling).await, "q:0", "{version}");

	let (old, mut first) = claimed(version, &edge, "pool/p").await;
	for group in 0..3 {
		pool.write("pool/p", &format!("old:{group}"));
		assert_eq!(read(&mut first).await, format!("old:{group}"), "{version}");
	}
	drop(first);
	pool.close("pool/p");
	settle().await;

	let (fresh, mut returning) = claimed(version, &edge, "pool/p").await;
	assert!(!fresh.is_clone(&old), "{version}: joined the old output");
	assert_eq!(*pool.answered.borrow(), 3, "{version}: the worker was not asked again");
	pool.write("pool/p", "new:0");
	assert_eq!(read(&mut returning).await, "new:0", "{version}");

	pool.write("pool/q", "q:1");
	assert_eq!(
		read(&mut sibling).await,
		"q:1",
		"{version}: the sibling lost its reader"
	);
}

macro_rules! claim_restart_tests {
	($($name:ident: $version:literal,)*) => {
		$(
			#[kio::test]
			async fn $name() {
				kio::clock::timeout(TEST_TIMEOUT, claim_restart($version))
					.await
					.expect("timed out");
			}
		)*
	};
}

claim_restart_tests! {
	claim_restart_lite05: "moq-lite-05",
	claim_restart_lite06: "moq-lite-06",
	claim_restart_lite07: "moq-lite-07-wip",
	claim_restart_ietf18: "moq-transport-18",
	claim_restart_ietf22: "moq-transport-22",
}

/// A mid-stream priority change on a viewer's subscription reaches the publisher's
/// aggregate, directly or through a relay (`P -> R -> V`), and on an old identity after
/// an identity switch left the subscription on it.
async fn priority_update(version: &str, relayed: bool, switch: bool) {
	let version: Version = version.parse().unwrap();
	let case = format!("{version} relayed={relayed} switch={switch}");
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let mut links = Vec::new();
	if relayed {
		links.push(link(version, &publisher, &relay).await);
		links.push(link(version, &relay, &viewer).await);
	} else {
		links.push(link(version, &publisher, &viewer).await);
	}

	let (a, b) = identities();
	let old = publisher
		.route("live", origin::RouteOptions::default().with_identity(a, 0))
		.unwrap();
	let old_track = old.broadcast().create_track("video", timed()).unwrap();
	let mut announced = viewer.consume().routes();
	assert!(
		matches!(
			next_event(&mut announced).await,
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				..
			}
		),
		"{case}"
	);

	let (_held, mut subscription) = subscribe(&viewer, "live").await;
	write(&old_track, "old:0");
	assert_eq!(read(&mut subscription).await, "old:0", "{case}");

	let _new = switch.then(|| {
		publisher
			.route("live", origin::RouteOptions::default().with_identity(b, 0))
			.unwrap()
	});
	if switch {
		expect_restart(version, &mut announced, "live").await;
	}

	// Demoted, promoted, then back to the default, each reaching the publisher before the
	// viewer reads again: nothing waits for its next read to forward it.
	for (group, priority) in [-2, 1, 0].into_iter().enumerate() {
		let mut preferences = subscription.subscription();
		for range in &mut preferences.ranges {
			range.priority = priority;
		}
		subscription.update(preferences).unwrap();
		settle().await;
		let seen = (old_track.subscription())
			.and_then(|subscription| subscription.ranges.iter().map(|range| range.priority).max());
		assert_eq!(seen, Some(priority), "{case}: the publisher saw {seen:?}");
		let tag = format!("old:{}", group + 1);
		write(&old_track, &tag);
		assert_eq!(read(&mut subscription).await, tag, "{case}");
	}
}

macro_rules! priority_update_tests {
	($($name:ident: $version:literal,)*) => { $(
		#[kio::test]
		async fn $name() {
			for relayed in [false, true] {
				for switch in [false, true] {
					kio::clock::timeout(TEST_TIMEOUT, priority_update($version, relayed, switch))
						.await
						.expect("timed out");
				}
			}
		}
	)* };
}

priority_update_tests! {
	priority_update_lite06: "moq-lite-06",
	priority_update_lite07: "moq-lite-07-wip",
	priority_update_ietf18: "moq-transport-18",
	priority_update_ietf22: "moq-transport-22",
}

/// An endpoint replacing its own broadcast ends the old identity for its reader: the
/// broadcast handed out first has closed by the time its replacement is handed out, as
/// one a publisher ended, not one held in case its route returns.
#[kio::test]
async fn an_endpoint_replacing_its_broadcast_ends_the_old_one() {
	let version: Version = "moq-lite-07-wip".parse().unwrap();
	let endpoint = || {
		let (producer, driver) = origin::Producer::new(origin::Config::default());
		support::harness::spawn(driver);
		producer
	};
	let publisher = endpoint();
	let viewer = endpoint();
	let _session = link(version, &publisher, &viewer).await;
	let old = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let old_track = old.broadcast().create_track("video", timed()).unwrap();
	let mut following = viewer.consume().follow("live", None).unwrap();
	let held = following.available().await.unwrap().expect("the first identity");
	let mut subscription = held.track("video").unwrap().subscribe(None).await.unwrap();
	write(&old_track, "old:0");
	assert_eq!(read(&mut subscription).await, "old:0");
	settle().await;

	let _replacement = publisher.route("live", origin::RouteOptions::default()).unwrap();
	let next = kio::clock::timeout(Duration::from_secs(10), following.available())
		.await
		.expect("the takeover hung")
		.unwrap()
		.expect("the replacement");
	assert!(!next.is_clone(&held));
	assert!(held.is_closed(), "the replaced broadcast is still open");

	// The subscription already on it stays.
	write(&old_track, "old:1");
	assert_eq!(read(&mut subscription).await, "old:1");
}
