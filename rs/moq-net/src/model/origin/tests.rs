use super::*;
use crate::frame::Frame;

#[test]
fn consumer_is_unwind_safe() {
	fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	assert_unwind_safe::<Consumer>();
}

#[test]
fn max_hops_caps_at_the_wire_bound() {
	assert_eq!(Config::default().max_hops.get(), MAX_HOPS);
	for (max, effective) in [(1, 1), (6, 6), (32, 32), (33, 32), (usize::MAX, 32)] {
		let config = Config {
			max_hops: NonZeroUsize::new(max).unwrap(),
			..Default::default()
		};
		let (producer, _driver) = Producer::new(config);
		let scoped = producer.scope("room", &Prefixes::all()).unwrap();
		assert_eq!(scoped.config().max_hops.get(), effective);
		assert_eq!(
			scoped.consume().forwardable().horizon.max_hops.map(NonZeroUsize::get),
			Some(effective)
		);
	}
}
#[cfg(feature = "async")]
use crate::test_tracing::count_drop_warnings;
use futures_util::FutureExt;
use std::sync::atomic::AtomicBool;

fn origin(id: u64) -> Hop {
	Hop::new(id).unwrap()
}

fn node(id: u64) -> crate::NodeId {
	crate::NodeId::new(id).unwrap()
}

/// One publisher identity, shared by every route in a test that resumes across them.
fn identity() -> crate::Identity {
	"01900000-0000-7000-8000-000000000001".parse().unwrap()
}

/// A session of `node` whose peer forwards nothing and asked for every claim.
fn route_stream(node: &crate::route::Node) -> crate::route::node::Stream {
	use crate::route::relay;
	let port = relay::Port {
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		role: relay::Role::Scoped(Vec::new()),
	};
	let stream = node.connect(1, port).unwrap();
	let ask = relay::Edit {
		remove: Vec::new(),
		add: vec![Path::empty()],
	};
	stream.recv(relay::Msg::Ask(ask)).unwrap();
	stream.flush();
	stream
}

/// The claims `stream` has queued for its peer: each path, and whether it is live.
fn route_changes(stream: &crate::route::node::Stream) -> Vec<(Path, bool)> {
	use crate::route::relay;
	std::iter::from_fn(|| stream.try_wire())
		.filter_map(|msg| match msg {
			relay::Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.map(|((path, _), change)| (path, matches!(change, relay::Change::Live(_))))
		.collect()
}

/// The forwarding node of the relay `relay`.
fn node_id(relay: u64) -> crate::route::NodeName {
	crate::route::NodeName::new(crate::NodeId::new(relay).unwrap())
}

fn hops(ids: &[u64]) -> Hops {
	let mut list = Hops::new();
	for &id in ids {
		list.push(if id == 0 { Hop::UNKNOWN } else { origin(id) }).unwrap();
	}
	list
}

/// The scope granting these prefixes: each spelled as its subtree pattern.
fn scopes(prefixes: &[&str]) -> Prefixes {
	prefixes
		.iter()
		.map(|prefix| crate::Prefix::try_from(*prefix).unwrap())
		.collect()
}

/// A track whose outcome is already an error still serves its finished history through
/// a front: learning the info and the outcome in one driver poll must not refuse it.
#[test]
fn an_errored_copy_serves_history_before_its_outcome() {
	let now = Instant::ZERO;
	let waiter = kio::Waiter::noop();
	let (producer, mut driver) = Producer::new(Config::from(origin(1)));
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let broadcast = broadcast::Info::new().produce();
	let track = broadcast.reserve_track("video").unwrap();

	let mut requesting = producer.consume().request("room", None);
	driver.poll(now, &waiter).unwrap();
	let Poll::Ready(Some(request)) = server.poll_requested(&waiter) else {
		panic!("the route receives the request");
	};
	request.serve(&broadcast);
	driver.poll(now, &waiter).unwrap();
	let Poll::Ready(Ok(remote)) = requesting.poll_ok(&waiter) else {
		panic!("the broadcast resolves");
	};
	let subscribing = remote.track("video").unwrap().subscribe(None);
	driver.poll(now, &waiter).unwrap();
	assert!(subscribing.poll_ok(&waiter).is_pending());

	// The query is already in flight when metadata and the abort arrive together.
	let track = track.accept(track::Info::timed());
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"history".as_ref()))
		.unwrap();
	group.finish().unwrap();
	track.abort(Error::Stream(crate::StreamError::App(7))).unwrap();
	driver.poll(now, &waiter).unwrap();
	let Poll::Ready(Ok(mut subscriber)) = subscribing.poll_ok(&waiter) else {
		panic!("the errored copy's info resolves");
	};
	let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the finished history is still readable");
	};
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("the history's frame is still readable");
	};
	assert_eq!(frame.payload.as_ref(), b"history");
	assert!(matches!(
		subscriber.poll_recv_group(&waiter),
		Poll::Ready(Err(Error::Stream(crate::StreamError::App(7))))
	));
}

/// Ending a logical track must finish its metadata producer as well as its routes,
/// without losing the source's final group or warning about an unfinished writer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_logical_track_does_not_warn() {
	let warns = count_drop_warnings("track::Producer dropped without finish", || {
		let broadcast = Arc::new(broadcast::Info::default());
		let source = track::Producer::new(broadcast.clone(), "catalog.json", crate::track::Info::timed());
		let mut group = source.create_empty(7u64.into()).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"snapshot".as_ref()))
			.unwrap();
		group.finish().unwrap();
		let source = source.finish().unwrap();

		let routes = crate::model::resume::Producer::new();
		routes.serve(source.consume());
		let request = track::RouteRequest::new(broadcast, "catalog.json", routes.consume());
		let consumer = request.consume();
		let weak = request.weak();
		let accepted = request.accept(track::Info::default());
		let mut io = TrackIo {
			ready: crate::util::QueueWake::new("catalog.json".into(), kio::Queue::new()),
			park: Default::default(),
			logical: Logical::Accepted(accepted),

			weak,
			routes,
			query: None,
			staged: None,
			copy: None,
			reached: None,
			passed: None,
			leaving: None,
			held: None,
			wanted: true,
			watch: None,
			sweep: Sweeping::new(&crate::clock::sim()),
		};
		let mut subscriber = consumer.subscribe(None).now_or_never().unwrap().unwrap();
		io.end(Ok(()));

		let mut group = subscriber.recv_group().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(group.start, 7);
		let frame = group.read_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(frame.payload.as_ref(), b"snapshot");
		assert!(subscriber.recv_group().now_or_never().unwrap().unwrap().is_none());
	});
	assert_eq!(warns, 0, "a clean logical end must not drop an unfinished producer");
}

/// A torn-down origin ends the logical tracks its fronts were serving, rather than warn about
/// producers dropped unfinished.
#[kio::test]
#[cfg(feature = "async")]
async fn teardown_ends_the_logical_tracks() {
	let (producer, mut driver) = Producer::new(Config::from(origin(1)));
	let consumer = producer.consume();
	let source = producer.route("room", RouteOptions::default()).unwrap();
	let _source_track = source.broadcast().create_track("video", None).unwrap();
	let waiter = kio::Waiter::noop();

	// The driver runs the front that answers each of these.
	let mut request = Box::pin(consumer.request("room", None));
	let front = loop {
		driver.poll(kio::clock::now(), &waiter).unwrap();
		if let Some(front) = request.as_mut().now_or_never() {
			break front.unwrap();
		}
		kio::clock::sim::yield_now().await;
	};
	let track = front.track("video").unwrap();
	let mut subscribing = Box::pin(track.subscribe(None));
	let subscriber = loop {
		driver.poll(kio::clock::now(), &waiter).unwrap();
		if let Some(subscriber) = subscribing.as_mut().now_or_never() {
			break subscriber.unwrap();
		}
		kio::clock::sim::yield_now().await;
	};

	let warns = count_drop_warnings("track::Producer dropped without finish", || drop(driver));
	assert_eq!(warns, 0, "a torn-down front must not drop an unfinished track");
	drop(subscriber);
}

#[kio::test]
async fn default_config_mints_a_real_hop() {
	let config = Config::default();
	let (producer, _driver) = Producer::new(config.clone());
	assert!(
		producer.node().get() < 1 << 53,
		"older JS clients decode it as a number"
	);
	assert_eq!(producer.consume().node(), producer.node());
	// One config, or the config an origin reports, builds a new node each time: a
	// Relay ID names one run.
	let (again, _driver) = Producer::new(config);
	let (rebuilt, _driver) = Producer::new(producer.config());
	assert_ne!(again.node(), producer.node());
	assert_ne!(rebuilt.node(), producer.node());
}

#[kio::test]
async fn random_hops_fit_legacy_lite_clients() {
	for _ in 0..32 {
		assert!(Hop::random().id() < 1u64 << 53);
	}
}

/// Yield to the driver until `check` passes, bounded so a bug fails instead
/// of hanging.
#[cfg(feature = "async")]
async fn settle(mut check: impl FnMut() -> bool) {
	for _ in 0..100 {
		if check() {
			return;
		}
		kio::clock::sim::yield_now().await;
	}
	panic!("condition never settled");
}

/// Yield to the driver until the server's front watcher delivers a request.
#[cfg(feature = "async")]
async fn queued(server: &Claim) -> Request {
	let mut request = None;
	settle(|| match server.poll_requested(&kio::Waiter::noop()) {
		Poll::Ready(Some(popped)) => {
			request = Some(popped);
			true
		}
		_ => false,
	})
	.await;
	request.unwrap()
}

/// Yield to the driver until the subscription has its next group or its end.
#[cfg(feature = "async")]
async fn next_group(subscription: &mut crate::track::Subscriber) -> Result<Option<crate::group::Consumer>, Error> {
	let mut next = None;
	settle(|| match subscription.poll_recv_group(&kio::Waiter::noop()) {
		Poll::Ready(result) => {
			next = Some(result);
			true
		}
		Poll::Pending => false,
	})
	.await;
	next.unwrap()
}

#[kio::test]
async fn announce_and_retract() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	announced.assert_next_wait();

	let announcement = producer.announce("room/alice", RouteInfo::new()).unwrap();
	let route = announced.expect_next_active("room/alice").await;
	assert!(route.hops.is_empty());
	assert_eq!(route.cost, Cost::default());
	announced.assert_next_wait();

	drop(announcement);
	announced.expect_next_ended("room/alice").await;
	announced.assert_next_wait();
}

/// A consumer is synced once a snapshot lands and it has read what came before.
#[test]
fn synced_after_the_snapshot_and_its_events() {
	let producer = origin(1).produce();
	let snapshot = producer.snapshot("room");
	let mut announced = producer.consume().routes();
	assert!(!announced.is_synced(), "a snapshot in flight holds it");

	let _alice = producer.announce("room/alice", RouteInfo::new()).unwrap();
	drop(snapshot);
	assert!(!announced.is_synced(), "never before an earlier event is read");

	announced.assert_next_active("room/alice");
	assert!(announced.is_synced());

	// A later announcement is news, not part of what it synced with.
	let _bob = producer.announce("room/bob", RouteInfo::new()).unwrap();
	assert!(announced.is_synced());
}

/// Without any session feeding it, a consumer syncs on its own replay.
#[test]
fn a_local_origin_catches_up_on_its_replay() {
	let producer = origin(1).produce();
	let mut empty = producer.consume().routes();
	assert!(empty.is_synced(), "nothing to wait on");
	empty.assert_next_wait();

	let _alice = producer.announce("room/alice", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	assert!(!announced.is_synced(), "the replay is owed");
	announced.assert_next_active("room/alice");
	assert!(announced.is_synced());
}

#[test]
fn initial_routes_precede_live_prefixes() {
	let producer = origin(1).produce();
	let _initial = producer.announce("z/initial", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	let _live = producer.announce("a/live", RouteInfo::new()).unwrap();
	announced.assert_next_active("z/initial");
	assert!(announced.is_synced());
}

#[test]
fn stalled_initial_replay_collapses_churn_without_a_backlog() {
	let producer = origin(1).produce();
	let initial = producer.announce("z/initial", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	for i in 0..1_000 {
		let transient = producer.announce(format!("a/{i}"), RouteInfo::new()).unwrap();
		initial.update(RouteInfo::new().with_cost(i)).unwrap();
		drop(transient);
		assert_eq!(announced.state.read().pending.len(), 1);
	}
	announced.assert_next_active("z/initial");
	assert!(announced.is_synced());
	announced.assert_next_wait();
}

/// A start and end that cancel before being read are owed nothing.
#[test]
fn a_cancelled_start_still_catches_up() {
	let producer = origin(1).produce();
	let snapshot = producer.snapshot("");
	let mut announced = producer.consume().routes();

	let alice = producer.announce("room/alice", RouteInfo::new()).unwrap();
	drop(snapshot);
	assert!(!announced.is_synced());
	drop(alice);
	assert!(announced.is_synced(), "the pair cancelled");
	announced.assert_next_wait();
}

/// A re-price of a route already read is not owed: the set of prefixes is unchanged.
#[test]
fn an_update_is_not_owed() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let alice = producer.announce("room/alice", RouteInfo::new()).unwrap();
	announced.assert_next_active("room/alice");

	let snapshot = producer.snapshot("");
	alice.update(RouteInfo::new().with_cost(5)).unwrap();
	drop(snapshot);
	assert!(announced.is_synced());
}

/// A snapshot taken after syncing (a reconnect) holds it again until it lands.
#[test]
fn a_new_snapshot_takes_sync_back() {
	let producer = origin(1).produce();
	let announced = producer.consume().routes();
	assert!(announced.is_synced());

	let snapshot = producer.snapshot("room/alice");
	assert!(!announced.is_synced(), "a snapshot beneath the scope holds it");
	let second = producer.snapshot("");
	drop(snapshot);
	assert!(!announced.is_synced(), "every current snapshot must land");
	drop(second);
	assert!(announced.is_synced());
}

/// Only snapshots that could present on a consumer hold it.
#[test]
fn only_overlapping_snapshots_hold() {
	let producer = origin(1).produce();
	let room = producer.consume().scope("room", &Prefixes::all()).unwrap();

	let other = producer.snapshot("other");
	assert!(room.routes().is_synced(), "a disjoint prefix");

	let above = producer.snapshot("");
	let announced = room.routes();
	assert!(!announced.is_synced(), "a snapshot above the root covers it");
	drop(above);
	assert!(announced.is_synced());

	drop(other);

	// A local view never waits on a peer's routes.
	let _peer = producer.clone().with_link(Link::Peer).snapshot("room");
	assert!(producer.consume().local().routes().is_synced());
	assert!(!producer.consume().routes().is_synced());
}

/// A source shadowed by a mount can present nothing on the handle, so it never holds it.
#[test]
fn a_shadowed_snapshot_never_holds() {
	let producer = origin(1).produce();
	let project = mounted(&producer, "p1", &[""]).with_hidden(true);
	let announced = project.routes();
	assert!(announced.is_synced());

	let shadowed = producer.snapshot("p1/.svc");
	assert!(announced.is_synced(), "a snapshot in flight under the hole");
	assert!(project.routes().is_synced(), "a reader registering past one");
	drop(shadowed);

	let _target = producer.snapshot(".svc/p1");
	assert!(!announced.is_synced(), "the mount's target does hold it");
}

/// A source under a hidden segment holds only the readers that opt into hidden routes.
#[test]
fn a_hidden_snapshot_holds_only_hidden_readers() {
	let producer = origin(1).produce();
	let announced = producer.consume().routes();
	let _stats = producer.snapshot(".stats");
	assert!(announced.is_synced(), "a snapshot in flight under a hidden segment");
	assert!(producer.consume().routes().is_synced(), "a reader registering past one");
	assert!(!producer.consume().with_hidden(true).routes().is_synced());
}

/// A waiter parked on syncing is woken when it does.
#[test]
fn catching_up_wakes_the_waiter() {
	struct Woken(AtomicBool);
	impl Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let producer = origin(1).produce();
	let snapshot = producer.snapshot("");
	let announced = producer.consume().routes();
	let woken = Arc::new(Woken(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
	assert!(announced.poll_synced(&waiter).is_pending());
	drop(snapshot);
	assert!(woken.0.load(Ordering::SeqCst), "not woken");
	assert!(announced.poll_synced(&waiter).is_ready());
}

/// A session joining or landing short of the last one wakes no parked cursor, so a
/// relay's announce feeds stay idle while peers connect.
#[test]
fn holding_back_wakes_nobody() {
	struct Woken(AtomicBool);
	impl Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let woken = Arc::new(Woken(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
	assert!(announced.poll_next(&waiter).is_pending());
	assert!(announced.poll_synced(&waiter).is_ready());

	let first = producer.snapshot("");
	let second = producer.snapshot("room");
	drop(first);
	assert!(!woken.0.load(Ordering::SeqCst), "woken while still held back");
	drop(second);
	assert!(woken.0.load(Ordering::SeqCst), "the last landing wakes");
}

/// A `.`-prefixed segment below the requested prefix hides a route from
/// discovery unless the reader opts in; one inside the prefix does not.
#[kio::test]
async fn hidden_routes_need_an_opt_in() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let _visible = producer.announce("room/alice", RouteInfo::new()).unwrap();
	let _stats = producer.announce(".stats/node", RouteInfo::new()).unwrap();
	let _nested = producer.announce("room/.internal", RouteInfo::new()).unwrap();
	// Only a leading dot hides: a suffix is part of the name.
	let _suffix = producer.announce("room/catalog.pro", RouteInfo::new()).unwrap();

	let mut announced = consumer.routes();
	announced.expect_next_active("room/alice").await;
	announced.expect_next_active("room/catalog.pro").await;
	announced.assert_next_wait();

	let mut announced = consumer.clone().with_hidden(true).routes();
	announced.expect_next_active(".stats/node").await;
	announced.expect_next_active("room/.internal").await;
	announced.expect_next_active("room/alice").await;
	announced.expect_next_active("room/catalog.pro").await;
	announced.assert_next_wait();

	// Naming the dot segment lists what is under it, by root or by pattern.
	let mut announced = consumer.scope(".stats", &Prefixes::all()).unwrap().routes();
	announced.expect_next_active("node").await;
	announced.assert_next_wait();
	let mut announced = consumer.scope("", &scopes(&["room/.internal"])).unwrap().routes();
	announced.expect_next_active("room/.internal").await;
	announced.assert_next_wait();
}

/// Hiding narrows discovery only: an exact request resolves without an opt-in.
#[kio::test]
#[cfg(feature = "async")]
async fn hidden_broadcast_resolves_by_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let broadcast = producer.route(".stats/node", RouteOptions::hidden()).unwrap();
	broadcast.announce().unwrap();

	consumer.routes().assert_next_wait();
	let resolved = consumer.request(".stats/node", None).await.expect("resolves");
	assert_eq!(resolved.info().path.as_str(), ".stats/node");
}

/// An excluded subtree is neither discovered nor resolved, even under a route
/// covering it, while its hidden siblings and the covering route still show.
#[kio::test]
#[cfg(feature = "async")]
async fn exclude_hides_and_refuses_the_subtree() {
	let producer = origin(1).produce();
	let _claim = producer.announce("p1", RouteInfo::new()).unwrap();
	let _cam = producer.route("p1/cam", RouteOptions::default()).unwrap();
	let _private = producer.route("p1/.private/cam", RouteOptions::default()).unwrap();
	let _overlay = producer.route("p1/.pro/cam", RouteOptions::default()).unwrap();
	let consumer = producer
		.consume()
		.scope("p1", &Prefixes::all())
		.unwrap()
		.with_hidden(true)
		.exclude(".pro")
		.unwrap();

	let mut announced = consumer.routes();
	announced.expect_next_active("").await;
	announced.expect_next_active(".private/cam").await;
	announced.expect_next_active("cam").await;
	announced.assert_next_wait();

	consumer.request("cam", None).await.expect("resolves");
	for path in [".pro", ".pro/cam", ".pro/cam/.pro/transcode.hang"] {
		let refused = consumer.request(path, None).now_or_never().expect("refused at once");
		assert!(
			matches!(refused, Err(Error::Stream(crate::StreamError::Unauthorized))),
			"{path}"
		);
		assert!(
			matches!(
				consumer.follow(path, None),
				Err(Error::Stream(crate::StreamError::Unauthorized))
			),
			"{path}"
		);
	}
	// Only whole segments: a sibling sharing the prefix text is untouched.
	let _sibling = producer.route("p1/.prod", RouteOptions::default()).unwrap();
	announced.expect_next_active(".prod").await;
}

/// An exclusion inside a mount carves the target, and one over the mount point
/// drops the mount.
#[kio::test]
async fn exclude_reaches_into_a_mount() {
	let producer = origin(1).produce();
	let _foo = producer.route(".svc/p1/foo", RouteOptions::default()).unwrap();
	let _bar = producer.route(".svc/p1/bar", RouteOptions::default()).unwrap();
	let _cam = producer.route("p1/cam", RouteOptions::default()).unwrap();
	let project = mounted(&producer, "p1", &[""]).with_hidden(true);

	let mut announced = project.exclude(".svc/foo").unwrap().routes();
	announced.expect_next_active("cam").await;
	announced.expect_next_active(".svc/bar").await;
	announced.assert_next_wait();

	let mut announced = project.exclude(".svc").unwrap().routes();
	announced.expect_next_active("cam").await;
	announced.assert_next_wait();

	// Rooted inside the mount, the exclusion moves onto the target.
	let mut inside = project
		.scope(".svc", &Prefixes::all())
		.unwrap()
		.exclude("foo")
		.unwrap()
		.routes();
	inside.expect_next_active("bar").await;
	inside.assert_next_wait();
}

/// A project-rooted handle reading `.svc` from the fleet-wide `.svc/<pid>`.
fn mounted(producer: &Producer, pid: &str, prefixes: &[&str]) -> Consumer {
	producer
		.mount(format!("{pid}/.svc"), format!(".svc/{pid}"))
		.unwrap()
		.scope(pid, &scopes(prefixes))
		.unwrap()
		.consume()
}

/// A request through a mount is a request for the target path: it joins the
/// one front there, so the fleet-wide claim is asked once for both readers.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_resolves_on_the_target_front() {
	let producer = origin(1).produce();
	let server = producer.forward(".svc", RouteInfo::new()).unwrap();
	let project = mounted(&producer, "p1", &[""]);

	let through = project.request(".svc/foo", None);
	let direct = producer.consume().request(".svc/p1/foo", None);

	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), ".svc/p1/foo");
	assert!(server.poll_requested(&kio::Waiter::noop()).is_pending());
	let source = broadcast::Info::new().produce();
	request.serve(&source);

	let through = through.await.expect("resolves");
	let direct = direct.await.expect("resolves");
	assert!(through.is_clone(&direct));
	// Named by what the reader asked for.
	assert_eq!(through.info().path.as_str(), ".svc/foo");
}

/// Routes under the target, and the claim covering it, present under the
/// mount; what the origin holds at the mounted path itself does not.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_presents_target_routes_under_the_mount() {
	let producer = origin(1).produce();
	let _claim = producer.announce(".svc", RouteInfo::new()).unwrap();
	let foo = producer.route(".svc/p1/foo", RouteOptions::default()).unwrap();
	let _other = producer.route(".svc/p2/bar", RouteOptions::default()).unwrap();
	let _cam = producer.route("p1/cam", RouteOptions::default()).unwrap();
	let _shadowed = producer.route("p1/.svc/forged", RouteOptions::default()).unwrap();
	let project = mounted(&producer, "p1", &[""]);

	// A dot segment hides the mount like any other.
	let mut announced = project.routes();
	announced.expect_next_active("cam").await;
	announced.assert_next_wait();

	let mut announced = project.clone().with_hidden(true).covering().routes();
	announced.expect_next_active("cam").await;
	announced.expect_next_active(".svc").await;
	announced.expect_next_active(".svc/foo").await;
	announced.assert_next_wait();

	// Rooted inside the mount, the claim covers the root itself.
	let mut inside = project.scope(".svc", &Prefixes::all()).unwrap().covering().routes();
	inside.expect_next_active("").await;
	inside.expect_next_active("foo").await;
	inside.assert_next_wait();

	drop(foo);
	announced.expect_next_ended(".svc/foo").await;
	inside.expect_next_ended("foo").await;
	announced.assert_next_wait();

	// The shadowed path never resolves: the mount answers for it.
	let err = project.request(".svc/forged", None).await.err().unwrap();
	assert!(
		matches!(
			err,
			Error::Stream(crate::StreamError::NotFound) | Error::Stream(crate::StreamError::Unroutable)
		),
		"{err:?}"
	);
}

/// The handle's own patterns authorize a path through the mount, named as the
/// handle names it.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_authorizes_the_named_path() {
	let producer = origin(1).produce();
	let _foo = producer.route(".svc/p1/foo", RouteOptions::default()).unwrap();
	let _bar = producer.route(".svc/p1/bar", RouteOptions::default()).unwrap();

	let granted = mounted(&producer, "p1", &["foo", ".svc/foo"]);
	granted.request(".svc/foo", None).await.expect("granted");
	let refused = granted
		.request(".svc/bar", None)
		.now_or_never()
		.expect("refused at once");
	assert!(matches!(refused, Err(Error::Stream(crate::StreamError::Unauthorized))));
	let mut announced = granted.clone().with_hidden(true).routes();
	announced.expect_next_active(".svc/foo").await;
	announced.assert_next_wait();

	let narrower = mounted(&producer, "p1", &["foo"]);
	let refused = narrower
		.request(".svc/foo", None)
		.now_or_never()
		.expect("refused at once");
	assert!(matches!(refused, Err(Error::Stream(crate::StreamError::Unauthorized))));
	narrower.clone().with_hidden(true).routes().assert_next_wait();

	// Another project's mount reaches its own target, never this one's.
	let other = mounted(&producer, "p2", &[""]);
	other.clone().with_hidden(true).routes().assert_next_wait();
	let err = other.request(".svc/foo", None).await.err().unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));
}

/// A target at the maximum depth still presents its exact path: nothing a scope
/// covers beneath it fits there.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_keeps_a_max_depth_target() {
	let producer = origin(1).produce();
	let deep = vec!["d"; Path::MAX_PARTS].join("/");
	let _leaf = producer.route(deep.as_str(), RouteOptions::default()).unwrap();
	let project = producer
		.mount("p1/.svc", deep.as_str())
		.unwrap()
		.scope("p1", &Prefixes::all())
		.unwrap()
		.consume()
		.with_hidden(true);

	let mut announced = project.routes();
	announced.expect_next_active(".svc").await;
	announced.assert_next_wait();

	// Beneath the mount the target has no room: refused, never handed to a route.
	let err = project.request(".svc/x", None).await.err().unwrap();
	assert!(matches!(err, Error::BoundsExceeded(_)), "{err:?}");
	let inside = project.scope(".svc/x", &Prefixes::all()).unwrap();
	inside.routes().assert_next_wait();
}

/// A mount point deeper than its target never presents a route whose name
/// through the mount is past the depth limit, and a mount point past it is refused.
#[kio::test]
async fn mount_bounds_the_named_path() {
	let producer = origin(1).produce();
	let _near = producer.route("t/x", RouteOptions::default()).unwrap();
	let deep = format!("t/{}", vec!["d"; Path::MAX_PARTS - 1].join("/"));
	let _deep = producer.route(deep.as_str(), RouteOptions::default()).unwrap();
	let project = producer
		.mount("p1/a/b", "t")
		.unwrap()
		.scope("p1", &Prefixes::all())
		.unwrap()
		.consume();

	let mut announced = project.routes();
	announced.expect_next_active("a/b/x").await;
	announced.assert_next_wait();

	// Nor does the mount name it for a session's own listing, however its depth is counted.
	let escaped = format!("t/{}", vec![r"d\/d"; Path::MAX_PARTS / 2 - 1].join("/"));
	let [mounted] = &project.mounted(&Path::from_static("p1"))[..] else {
		panic!("one mount");
	};
	assert!(mounted.name(&Path::from_static("t/x")).is_some());
	for path in [deep, escaped] {
		assert_eq!(mounted.name(&Path::new(&path).unwrap()), None, "{path}");
	}

	let over = vec!["d"; Path::MAX_PARTS + 1].join("/");
	assert!(matches!(
		producer.mount(over.as_str(), "t"),
		Err(Error::BoundsExceeded(_))
	));
}

/// Nothing is published at or beneath a mount.
#[kio::test]
async fn mount_is_read_only() {
	let producer = origin(1).produce();
	let project = producer
		.mount("p1/.svc", ".svc/p1")
		.unwrap()
		.scope("p1", &Prefixes::all())
		.unwrap();
	assert!(matches!(
		project.route(".svc/foo", RouteOptions::hidden()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		project.forward(".svc", RouteInfo::new()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		project.forward(".svc/foo", RouteInfo::new()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	let _cam = project.route("cam", RouteOptions::default()).unwrap();
}

/// A claim serves its own subtree less the handle's mounts, whether whole or exact.
#[kio::test]
#[cfg(feature = "async")]
async fn a_claim_serves_no_path_inside_a_mount() {
	for exact in [false, true] {
		let producer = origin(1).produce();
		let mounted = match exact {
			true => producer.mount_exact("p1/.svc", ".svc/p1"),
			false => producer.mount("p1/.svc", ".svc/p1"),
		};
		let project = mounted.unwrap().scope("p1", &Prefixes::all()).unwrap();
		let server = project.claim("", RouteOptions::default()).unwrap();

		let consumer = producer.consume();
		for path in ["p1/.svc", "p1/.svc/foo"] {
			let refused = consumer.request(path, None).now_or_never().expect("refused at once");
			assert!(
				matches!(refused, Err(Error::Stream(crate::StreamError::Unroutable))),
				"{path}, exact: {exact}"
			);
		}
		// A reader rooted at the mount point is shown no route there either.
		let inside = consumer.scope("p1/.svc", &Prefixes::all()).unwrap();
		inside.covering().routes().assert_next_wait();

		// Only whole segments: a sibling sharing the mount point's text is the claim's own.
		for path in ["p1/cam", "p1/.svcs"] {
			let pending = consumer.request(path, None);
			let request = queued(&server).await;
			assert_eq!(request.path().as_str(), path);
			request.serve(broadcast::Info::new().produce());
			pending.await.expect("resolves outside the mount");
		}
	}
}

/// Whatever limits a handle, a claim it makes serves exactly the paths beneath the claim that
/// the handle could publish itself.
#[kio::test]
#[cfg(feature = "async")]
async fn a_claim_serves_what_its_handle_publishes() {
	let names = ["a", "b", ".c"];
	let mut paths: Vec<String> = names.iter().map(|name| name.to_string()).collect();
	for depth in 1..3 {
		let deeper: Vec<_> = (paths.iter())
			.filter(|path| path.split('/').count() == depth)
			.flat_map(|path| names.map(|name| format!("{path}/{name}")))
			.collect();
		paths.extend(deeper);
	}

	// Each limit alone and with every other, the mount above, at, or beneath the claims.
	for limits in 0..16 {
		for point in ["a", "a/b", "a/b/.c"] {
			let producer = origin(1).produce();
			let mut handle = producer.clone();
			if limits & 1 != 0 {
				handle = handle.mount(point, "target").unwrap();
			}
			if limits & 2 != 0 {
				handle = handle.mount_exact("b/a", "target").unwrap();
			}
			if limits & 4 != 0 {
				handle = handle.exclude("a/.c").unwrap();
			}
			if limits & 8 != 0 {
				handle = handle.exclude_hidden("a/b").unwrap();
			}
			for claim in ["", "a", "a/b"] {
				let Ok(_server) = handle.claim(claim, RouteOptions::default()) else {
					continue;
				};
				let consumer = producer.consume();
				let covering = Path::new(claim).unwrap();
				for path in paths
					.iter()
					.filter(|path| Path::new(path).unwrap().has_prefix(&covering))
				{
					let served = consumer.request(path.as_str(), None).now_or_never().is_none();
					let published = handle.route(path.as_str(), RouteOptions::hidden()).is_ok();
					assert_eq!(
						served, published,
						"limits {limits:#b} at {point}, claim {claim:?}, {path}"
					);
				}
			}
		}
	}
}

/// A mount reaches only what the handle already reaches, and mounts never nest.
#[kio::test]
async fn mount_never_widens_a_scope() {
	let (producer, _driver) = Producer::new(Config::from(origin(1)));
	let project = producer.scope("", &scopes(&["p1"])).unwrap();
	assert!(matches!(
		project.mount("p1/.svc", ".svc/p1"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	let mounted = producer.mount("p1/.svc", ".svc/p1").unwrap();
	assert!(matches!(mounted.mount("p1/.svc/x", ".other"), Err(Error::Duplicate)));
	assert!(matches!(mounted.mount("p1", ".other"), Err(Error::Duplicate)));
	// A target through a mount would read the subtree the mount shadows.
	assert!(matches!(mounted.mount("p2", "p1/.svc/x"), Err(Error::Duplicate)));
	assert!(matches!(mounted.mount("p2", "p1"), Err(Error::Duplicate)));
	// A mount point on a target would chain through it, in either order.
	assert!(matches!(mounted.mount(".svc/p1/x", ".other"), Err(Error::Duplicate)));
	assert!(matches!(mounted.mount(".svc", ".other"), Err(Error::Duplicate)));
	mounted.mount("p1/.other", ".other/p1").unwrap();
	// Mount points may share a target.
	mounted.mount("p2/.svc", ".svc/p1").unwrap();
	// A mount point overlapping its own target is refused like any other overlap.
	for (at, target) in [("a", "a/b"), ("a/b", "a"), ("a", "a")] {
		assert!(
			matches!(producer.mount(at, target), Err(Error::Duplicate)),
			"{at} -> {target}"
		);
	}
}

/// A mount never reads a subtree the handle was excluded from: not the target
/// itself, nor one above or beneath it.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_never_reaches_an_excluded_subtree() {
	let producer = origin(1).produce();
	let _secret = producer.route(".stats/node", RouteOptions::default()).unwrap();
	let excluded = producer.exclude(".stats").unwrap();
	for target in [".stats", ".stats/node", ""] {
		assert!(
			matches!(
				excluded.mount("view", target),
				Err(Error::Stream(crate::StreamError::Unauthorized))
			),
			"{target}"
		);
	}
	let partly = producer.exclude(".stats/node").unwrap();
	assert!(matches!(
		partly.mount("view", ".stats"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	// A target beside the excluded subtree mounts, and the exclusion still holds.
	let mounted = excluded.mount("view", "public").unwrap();
	let err = mounted.consume().request(".stats/node", None).await.err().unwrap();
	assert!(
		matches!(err, Error::Stream(crate::StreamError::Unauthorized)),
		"{err:?}"
	);
}

/// Egress through a mount counts under the path the reader named, so it
/// attributes to the reader's root rather than the fleet-wide target.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_egress_counts_under_the_named_path() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce();
	let _foo = producer.route(".svc/p1/foo", RouteOptions::default()).unwrap();
	let project = mounted(&producer, "p1", &[""])
		.with_stats(
			registry
				.tier(stats::Tier::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("p1"))),
		)
		.with_hidden(true);

	let mut announced = project.routes();
	announced.expect_next_active(".svc/foo").await;
	project.request(".svc/foo", None).await.expect("resolves");

	let mut report = stats::Report::default();
	registry.report(&mut report, crate::clock::Instant::now());
	let paths: Vec<_> = report
		.traffic
		.iter()
		.map(|entry| entry.path.as_str().to_string())
		.collect();
	assert_eq!(paths, ["p1/.svc/foo"]);
}

/// The paths `registry` holds a stats row for.
#[cfg(feature = "async")]
fn stats_rows(registry: &stats::Registry) -> Vec<String> {
	let mut report = stats::Report::default();
	registry.report(&mut report, crate::clock::Instant::now());
	report.traffic.iter().map(|entry| entry.path.to_string()).collect()
}

/// A request opens a stats row only once it is served: none for one out of scope, without a
/// route, waiting on its claim, or refused by it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_counts_only_once_it_is_served() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let consumer = producer
		.consume()
		.scope("", &scopes(&["room", "void"]))
		.unwrap()
		.with_stats(
			registry
				.tier(stats::Tier::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("viewer"))),
		);
	let waiter = &kio::Waiter::noop();
	let none: [&str; 0] = [];

	for path in ["other/alice", "void/alice"] {
		let lookup = consumer.lookup(Path::from_static(path), None);
		assert!(matches!(lookup.poll_ok(waiter), Poll::Ready(Err(_))), "{path}");
		assert_eq!(stats_rows(&registry), none, "{path}");
		assert!(consumer.request(path, None).await.is_err(), "{path}");
		assert_eq!(stats_rows(&registry), none, "{path}");
	}

	let refused = consumer.lookup(Path::from_static("room/alice"), None);
	let request = claim.requested().await.unwrap();
	assert!(refused.poll_ok(waiter).is_pending());
	assert_eq!(stats_rows(&registry), none, "a request still waiting on its claim");
	request.reject(Error::Stream(crate::StreamError::Unroutable));
	assert!(kio::wait(|waiter| refused.poll_ok(waiter)).await.is_err());
	assert_eq!(stats_rows(&registry), none, "a request its claim refused");

	let source = broadcast::Info::new().produce();
	let served = consumer.lookup(Path::from_static("room/bob"), None);
	claim.requested().await.unwrap().serve(&source);
	let _broadcast = kio::wait(|waiter| served.poll_ok(waiter)).await.expect("served");
	assert_eq!(stats_rows(&registry), ["room/bob"]);
}

/// Reads through an unmetered track handle count toward no session, while the metered
/// handle on the same broadcast still counts the same group.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unmetered_track_counts_nothing() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce();
	let route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = route
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let consumer = producer.consume().with_stats(
		registry
			.tier(stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("viewer"))),
	);
	let broadcast = consumer.request("room/alice", None).await.expect("resolves");
	let bytes = || -> u64 {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.map(|(_, _, traffic)| traffic.bytes)
			.sum()
	};

	let mut unmetered = broadcast
		.track("video")
		.unwrap()
		.unmetered()
		.subscribe(None)
		.await
		.unwrap();
	let mut metered = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"frame".as_ref()))
		.unwrap();
	group.finish().unwrap();

	let mut read = unmetered.recv_group().await.unwrap().expect("a group");
	assert_eq!(
		read.read_frame().await.unwrap().expect("a frame").payload.as_ref(),
		b"frame"
	);
	assert_eq!(bytes(), 0, "an unmetered read counts nothing");

	let mut read = metered.recv_group().await.unwrap().expect("a group");
	assert_eq!(
		read.read_frame().await.unwrap().expect("a frame").payload.as_ref(),
		b"frame"
	);
	assert_eq!(bytes(), 5, "the metered handle still counts");
}

/// A billed subscriber counts nothing it reads, whether read whole or in chunks, and
/// counts each frame its reader delivers.
#[kio::test]
#[cfg(feature = "async")]
async fn a_billed_track_counts_only_what_its_reader_delivers() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce();
	let route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = route
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let consumer = producer.consume().with_stats(
		registry
			.tier(stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("viewer"))),
	);
	let broadcast = consumer.request("room/alice", None).await.expect("resolves");
	let counted = || -> (u64, u64) {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.fold((0, 0), |(frames, bytes), (_, _, traffic)| {
				(frames + traffic.frames, bytes + traffic.bytes)
			})
	};

	let mut subscriber = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	let bill = subscriber.bill();
	let mut group = track.append_empty(crate::Timestamp::from_millis(0).unwrap()).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"dropped".as_ref()))
		.unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"sent".as_ref()))
		.unwrap();
	group.finish().unwrap();

	let mut read = subscriber.recv_group().await.unwrap().expect("a group");
	let mut chunked = read.clone();
	assert_eq!(
		read.read_frame().await.unwrap().expect("a frame").payload.as_ref(),
		b"dropped"
	);
	let sent = read.read_frame().await.unwrap().expect("a frame").payload;
	chunked
		.next_frame()
		.await
		.unwrap()
		.expect("a frame")
		.read_all()
		.await
		.unwrap();
	assert_eq!(counted(), (0, 0), "a read counts nothing");

	bill.deliver(sent.len() as u64);
	assert_eq!(counted(), (1, 4), "a delivered frame counts");
}

/// A group a fill answers is ingress like a group the publisher writes live: a relay
/// writes what a FETCH brings back through its track's requests.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetched_group_counts_as_ingress() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce().with_stats(
		registry
			.tier(stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("room"))),
	);
	let route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = route
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let requests = track.requests();
	let ingress = || -> u64 {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == stats::Role::Subscriber)
			.map(|(_, _, traffic)| traffic.bytes)
			.sum()
	};

	let mut live = track.create_empty(crate::group::Info { start: 1 }).unwrap();
	live.write_frame(Frame::new(crate::Timestamp::from_millis(1).unwrap(), b"live".as_ref()))
		.unwrap();
	live.finish().unwrap();
	assert_eq!(ingress(), 4);

	let fetch = track.consume().fetch_group(0, None);
	let fill = requests.requested_fill_group().await.unwrap();
	let mut fetched = fill
		.accept(crate::track::Info::timed())
		.unwrap()
		.expect("a fresh group");
	fetched
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"fetched".as_ref()))
		.unwrap();
	fetched.finish().unwrap();
	fetch.await.unwrap();
	assert_eq!(ingress(), 4 + 7, "the fetched group counts as well");
	let drift: u64 = registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| traffic.drift.total())
		.sum();
	assert_eq!(drift, 4, "a fetched group arrives behind the track's clock by design");

	// A reader outliving the publisher keeps the track's groups, not its session.
	let reader = track.consume();
	drop((track, requests, route, producer));
	let active: u64 = registry
		.snapshot()
		.sessions()
		.into_iter()
		.map(|(_, presence)| presence.active())
		.sum();
	assert_eq!(active, 0, "the publisher's session ended");
	drop(reader);
}

/// Dropping a track at its declared end ends the publisher's session too, whether a reader
/// still wants the track or only holds it: the reader keeps the groups, not the session.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dropped_finishing_track_releases_its_session() {
	for wanted in [true, false] {
		let registry = stats::Registry::new(stats::Config::new());
		let producer = origin(1).produce().with_stats(
			registry
				.tier(stats::Tier::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("room"))),
		);
		let route = producer.route("room/alice", RouteOptions::default()).unwrap();
		let mut track = route
			.broadcast()
			.create_track("video", crate::track::Info::timed())
			.unwrap();
		let subscriber = track.subscribe(None);
		let consumer = track.consume();
		track
			.create_empty(crate::group::Info { start: 0 })
			.unwrap()
			.finish()
			.unwrap();
		track.finish_at(crate::track::Position::group(3)).unwrap();
		let subscriber = wanted.then_some(subscriber);

		drop(track);
		drop((route, producer));
		let active: u64 = registry
			.snapshot()
			.sessions()
			.into_iter()
			.map(|(_, presence)| presence.active())
			.sum();
		assert_eq!(active, 0, "the publisher's session ended (wanted: {wanted})");
		drop((subscriber, consumer));
	}
}

/// A route that turns up later is filtered the same way as the replay.
#[kio::test]
async fn hidden_route_announced_later_stays_hidden() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	let mut opted = consumer.clone().with_hidden(true).routes();

	let hidden = producer.announce(".stats/node", RouteInfo::new()).unwrap();
	announced.assert_next_wait();
	opted.expect_next_active(".stats/node").await;

	drop(hidden);
	announced.assert_next_wait();
	opted.expect_next_ended(".stats/node").await;
}

#[kio::test]
async fn a_replayed_route_retracted_before_delivery_cancels() {
	let producer = origin(1).produce();
	let alice = producer.announce("alice", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	drop(alice);
	announced.assert_next_wait();
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_hidden_route_announces_its_own_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	let mut peer = consumer.clone().excluding(Hop::UNKNOWN).routes();

	// Created but not announced: invisible to local and peer cursors alike, even
	// once priced.
	let broadcast = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	broadcast.set_cost(3).unwrap();
	announced.assert_next_wait();
	peer.assert_next_wait();

	broadcast.announce().unwrap();
	assert_eq!(announced.expect_next_active("room/alice").await.cost, Cost::new(3));
	assert_eq!(peer.expect_next_active("room/alice").await.cost, Cost::new(3));

	// Re-pricing a visible route updates it in place.
	broadcast.set_cost(1).unwrap();
	assert_eq!(announced.expect_next_active("room/alice").await.cost, Cost::new(1));
	assert_eq!(peer.expect_next_active("room/alice").await.cost, Cost::new(1));

	// Off the air: the route retracts for everyone and the path is unroutable.
	broadcast.withdraw();
	announced.expect_next_ended("room/alice").await;
	peer.expect_next_ended("room/alice").await;
	broadcast.withdraw();
	announced.assert_next_wait();
	let err = consumer.request("room/alice", None).await.err().unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));

	// Back on the air, then the end of the broadcast retracts for good.
	broadcast.announce().unwrap();
	announced.expect_next_active("room/alice").await;
	peer.expect_next_active("room/alice").await;
	broadcast.broadcast().close();
	announced.expect_next_ended("room/alice").await;
	peer.expect_next_ended("room/alice").await;
	assert!(matches!(broadcast.announce(), Err(Error::Closed)));
	announced.assert_next_wait();
}

#[kio::test]
async fn a_route_retracts_with_its_last_clone() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();

	let route = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	let clone = route.clone();
	let source = route.broadcast().clone();
	route.announce().unwrap();
	announced.expect_next_active("room/alice").await;

	// A clone keeps the route alive; a broadcast producer does not.
	drop(route);
	announced.assert_next_wait();
	drop(clone);
	announced.expect_next_ended("room/alice").await;
	assert!(!source.consume().is_closed());
}

#[kio::test]
async fn publish_creates_and_announces_together() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let _broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	announced.expect_next_active("room/alice").await;
}

#[kio::test]
async fn announce_replays_to_late_cursor() {
	let producer = origin(1).produce();
	let _a = producer.announce("room/alice", RouteInfo::new()).unwrap();
	let _b = producer.announce("room/bob", RouteInfo::new()).unwrap();

	let mut announced = producer.consume().routes();
	// Replay follows the table traversal order.
	announced.expect_next_active("room/alice").await;
	announced.expect_next_active("room/bob").await;
	announced.assert_next_wait();
}

/// A claim broader than its producer's grant is filed at each granted prefix beneath it,
/// as many segments above it as it is broader, so it is shown only where it may serve.
#[kio::test]
async fn a_claim_is_filed_at_the_grant_prefixes_beneath_it() {
	let producer = origin(1).produce();
	let scoped = producer.scope("", &scopes(&["a/b", "a/c/d", "z"])).unwrap();

	let _a = scoped.announce("a", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	let mut seen = Vec::new();
	for _ in 0..2 {
		let event = announced.expect_next().await;
		let RouteKind::Start = event.kind else {
			panic!("should start: {event:?}");
		};
		seen.push((event.announce.prefix.to_string(), event.announce.route.lane.above));
	}
	seen.sort();
	assert_eq!(seen, [("a/b".to_string(), 1), ("a/c/d".to_string(), 2)]);
	announced.assert_next_wait();

	// A request outside the grant finds nothing to resolve through.
	let outside = Path::new("a/q").unwrap();
	assert!(producer.shared.lock().routes.covering(&outside).next().is_none());

	// Within a granted prefix, the claim is filed where it was announced.
	let _b = scoped.announce("z/y", RouteInfo::new()).unwrap();
	let route = announced.expect_next_active("z/y").await;
	assert_eq!(route.lane.above, 0);

	// Disjoint prefixes cannot be claimed at all.
	assert!(matches!(
		scoped.announce("other", RouteInfo::new()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
}

#[kio::test]
async fn cursor_keeps_an_overlapping_prefix_above_its_scope() {
	let producer = origin(1).produce();
	let _a = producer.announce("", RouteInfo::new()).unwrap();

	let consumer = producer.consume().scope("", &scopes(&["room"])).unwrap();
	let mut announced = consumer.clone().covering().routes();
	announced.expect_next_active("").await;
	consumer.routes().assert_next_wait();
}

#[kio::test]
async fn cursor_root_strips_prefix() {
	let producer = origin(1).produce();
	let _a = producer.announce("room/alice", RouteInfo::new()).unwrap();

	let consumer = producer.consume().scope("room", &Prefixes::all()).unwrap();
	let mut announced = consumer.routes();
	announced.expect_next_active("alice").await;
}

#[kio::test]
async fn best_route_wins_and_fails_over() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let expensive = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[10])).with_cost(5))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert_eq!(route.cost, Cost::new(5));

	// A cheaper route for the same prefix takes over in place.
	let cheap = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[20])).with_cost(1))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert_eq!(route.cost, Cost::new(1));

	// Losing the winner falls back to the survivor, still in place.
	drop(cheap);
	let route = announced.expect_next_active("room").await;
	assert_eq!(route.cost, Cost::new(5));

	// Losing the last retracts.
	drop(expensive);
	announced.expect_next_ended("room").await;
}

/// Pinned so `spreadHash` in `js/net` picks the same pool member for a path.
#[kio::test]
async fn spread_hash_matches_js() {
	assert_eq!(identity_key("pool/job-0", &"a".parse().unwrap()), 0x3df8f75a44f8eefb);
	assert_eq!(identity_key("pool/job-0", &"b".parse().unwrap()), 0x3df8f85a44f8f0ae);
}

/// Pinned so `js/net` breaks a tie between lite-07 claims as this does: by the
/// rendezvous hash of each origin node under a claim, and at a claim's own path by the
/// newest claim, which a re-price leaves in place.
#[kio::test]
async fn lite07_ties_match_js() {
	let identity = |name: &str| -> Identity { name.parse().unwrap() };
	assert_eq!(rendezvous("pool/job", &identity("a")), 0x3e128da0fff39252);
	assert_eq!(rendezvous("pool/job", &identity("b")), 0x3e128ca0fff3909f);

	let producer = origin(1).produce();
	let claim = |node: u64, name: &str, cost: u64| {
		RouteInfo::new()
			.with_identity(name.parse().unwrap(), 0)
			.with_cost(cost)
			.with_node(Some(node_id(node)))
	};
	let older = producer.forward("pool", claim(0x7a, "a", 5)).unwrap();
	let _newer = producer.forward("pool", claim(0x8b, "b", 1)).unwrap();
	older.update(older.route().unwrap().with_cost(1)).unwrap();

	let best = |path: &str| {
		let table = producer.shared.read();
		table
			.best_route(&Path::new(path).unwrap(), Horizon::default(), &HashSet::new(), |_| true)
			.and_then(|entry| entry.node)
	};
	assert_eq!(
		best("pool"),
		Some(node_id(0x8b)),
		"the newer claim keeps a tie a re-price made"
	);
	assert_eq!(
		best("pool/job"),
		Some(node_id(0x8b)),
		"the lower identity hash wins under the claims"
	);

	// A lite-06 route keys on its identity and chain under the older basis, a lite-07
	// claim on its identity under the standard one, each on its own: here the claim's
	// is lower.
	assert_eq!(identity_key("pool/job", &identity("b")), 0xd16a3821c67a2d25);
	let producer = origin(1).produce();
	let _claim = producer.forward("pool", claim(0x7a, "a", 1)).unwrap();
	let legacy = RouteInfo::new()
		.with_identity("b".parse().unwrap(), 0)
		.with_hops(hops(&[11]))
		.with_cost(1);
	let _legacy = producer.forward("pool", legacy).unwrap();
	let table = producer.shared.read();
	let winner = table
		.best_route(
			&Path::new("pool/job").unwrap(),
			Horizon::default(),
			&HashSet::new(),
			|_| true,
		)
		.and_then(|entry| entry.node);
	assert_eq!(winner, Some(node_id(0x7a)), "each route keyed on its own");
}

/// Equal-cost advertisers of one prefix share its paths: a set of requested
/// paths spreads across the pool, and one path always resolves to the same
/// advertiser, whatever order the routes arrived in. The split is a rendezvous
/// hash, so losing an advertiser moves only the paths it won.
#[kio::test]
async fn equal_cost_pool_spreads_paths() {
	const WORKERS: [u64; 4] = [10, 11, 12, 13];
	const PATHS: usize = 64;

	// The first hop of the route each path resolves to on a node whose pool
	// arrived in `order`.
	fn winners(order: impl Iterator<Item = u64>) -> Vec<Hop> {
		let producer = origin(1).produce();
		let _pool: Vec<Claim> = order
			.map(|id| {
				producer
					.forward(
						"pool",
						RouteInfo::new()
							.with_identity(format!("worker-{id}").parse().unwrap(), 0)
							.with_hops(hops(&[id]))
							.with_cost(3),
					)
					.unwrap()
			})
			.collect();
		let table = producer.shared.read();
		(0..PATHS)
			.map(|i| {
				let path = Path::new(&format!("pool/job-{i}")).unwrap();
				let entry = table
					.best_route(&path, Horizon::default(), &HashSet::new(), |_| true)
					.expect("the pool serves every path");
				entry.hops.iter().next().copied().unwrap()
			})
			.collect()
	}

	let forward = winners(WORKERS.into_iter());
	let reverse = winners(WORKERS.into_iter().rev());
	assert_eq!(forward, reverse, "a path must resolve the same way on every node");

	// Not an assertion about any two paths, which a correct hash may put on
	// one worker: only that the set does not pile onto a few.
	for worker in WORKERS {
		let share = forward.iter().filter(|hop| **hop == origin(worker)).count();
		assert!(share >= PATHS / 16, "worker {worker} took {share} of {PATHS} paths");
	}

	// A mod-N style hash would reshuffle most paths here.
	let lost = origin(WORKERS[1]);
	let survivors = winners(WORKERS.into_iter().filter(|id| origin(*id) != lost));
	for (i, (before, after)) in forward.iter().zip(&survivors).enumerate() {
		if *before != lost {
			assert_eq!(after, before, "pool/job-{i} moved off a surviving worker");
		}
	}
}

/// An identical route from a fresh announcement (a reconnect) wins at once. One that
/// mints its own identity is another stream, so consumers restart; one with the same
/// identity is the same stream, and nothing is delivered. Retracting the stale twin is
/// quiet either way.
#[kio::test]
async fn identical_reannounce_restarts_under_another_identity() {
	for named in [None, Some(identity())] {
		let producer = origin(1).produce();
		let mut announced = producer.consume().routes();
		let mut route = RouteInfo::new().with_hops(hops(&[10]));
		route.identity = named.clone();

		let old = producer.announce("room", route.clone()).unwrap();
		let first = announced.expect_next_active("room").await;
		assert_eq!(first.hops.as_slice(), hops(&[10]).as_slice());

		let _new = producer.announce("room", route).unwrap();
		match named {
			None => assert_eq!(announced.expect_next_restarted("room").await.hops, hops(&[10])),
			Some(_) => announced.assert_next_wait(),
		}

		drop(old);
		announced.assert_next_wait();
	}
}

/// A re-price of the winning route is an update in place, never a restart.
#[kio::test]
#[cfg(feature = "async")]
async fn a_reprice_is_an_update() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let route = producer.forward("room", RouteInfo::new().with_cost(3)).unwrap();
	announced.expect_next_active("room").await;

	route.update(RouteInfo::new().with_cost(5)).unwrap();
	match announced.next().await.expect("no next") {
		RouteEvent {
			kind: RouteKind::Update,
			announce: update,
		} => assert_eq!(update.route.cost, Cost::new(5)),
		other => panic!("should be an update: got {other:?}"),
	}
}

/// Swapping a route's auth is an update in place carrying the new auth, so the session
/// advertising it can renew its request.
#[kio::test]
#[cfg(feature = "async")]
async fn an_auth_swap_is_an_update() {
	let handle = crate::auth::Link::ietf();
	let first = handle.present(bytes::Bytes::from_static(b"first"), false).unwrap();
	let second = handle.present(bytes::Bytes::from_static(b"second"), false).unwrap();
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let route = producer
		.forward("room", RouteInfo::new().with_auth(first.clone()))
		.unwrap();
	assert_eq!(announced.expect_next_active("room").await.auth, Some(first));

	route.update(RouteInfo::new().with_auth(second.clone())).unwrap();
	match announced.next().await.expect("no next") {
		RouteEvent {
			kind: RouteKind::Update,
			announce: update,
		} => assert_eq!(update.route.auth, Some(second)),
		other => panic!("should be an update: got {other:?}"),
	}
}

/// An unread update keeps no replaced credential presented: once the route lets go of
/// it, the token withdraws, though the consumer has yet to read the update replacing it.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unread_update_keeps_no_replaced_credential() {
	let handle = crate::auth::Link::ietf();
	let first = handle.present(bytes::Bytes::from_static(b"first"), false).unwrap();
	let second = handle.present(bytes::Bytes::from_static(b"second"), false).unwrap();
	let presented = first.downgrade();
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let route = producer.forward("room", RouteInfo::new().with_auth(first)).unwrap();
	drop(announced.expect_next_active("room").await);

	route.update(RouteInfo::new().with_auth(second.clone())).unwrap();
	assert!(!presented.presented(), "the queued update kept the replaced credential");
	assert_eq!(announced.expect_next_active("room").await.auth, Some(second));
}

/// A change to a closed route fails and keeps nothing, so the route holds no
/// credential it was refused.
#[kio::test]
#[cfg(feature = "async")]
async fn a_closed_route_keeps_no_refused_change() {
	let handle = crate::auth::Link::ietf();
	let token = handle.present(bytes::Bytes::from_static(b"token"), false).unwrap();
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let route = producer.route("room", RouteOptions::hidden()).unwrap();
	route.announce().unwrap();
	announced.expect_next_active("room").await;
	route.broadcast().close();
	announced.expect_next_ended("room").await;

	assert!(matches!(route.set_auth(Some(token.clone())), Err(Error::Closed)));
	assert!(matches!(route.set_cost(7), Err(Error::Closed)));
	let control = route.state.control.lock();
	assert!(control.options.auth.is_none());
	assert_eq!(control.options.cost, Cost::default());
}

/// A replacement under another identity from a cluster peer at equal cost and chain
/// length, whose hash loses, competes with the lingering old route: nothing restarts and
/// requests stay on the old route until it is withdrawn, then consumers restart and a
/// re-request lands on the replacement. Every node ranks peer routes alike.
#[kio::test]
#[cfg(feature = "async")]
async fn an_equal_cost_peer_replacement_waits_for_the_old_route() {
	// Pinned in `spread_hash_matches_js`: identity `a` hashes below `b` for this path.
	// Restarts are delivered at once: the hold is not what this checks.
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	let peer = producer.clone().with_link(Link::Peer);
	let old = peer
		.forward(
			"pool/job-0",
			RouteInfo::new()
				.with_identity("a".parse().unwrap(), 0)
				.with_hops(hops(&[11])),
		)
		.unwrap();
	announced.expect_next_active("pool/job-0").await;

	let new = peer
		.forward(
			"pool/job-0",
			RouteInfo::new()
				.with_identity("b".parse().unwrap(), 0)
				.with_hops(hops(&[10])),
		)
		.unwrap();
	announced.assert_next_wait();

	let pending = consumer.request("pool/job-0", None);
	let request = queued(&old).await;
	let first = broadcast::Info::new().produce();
	request.serve(&first);
	let resolved = pending.await.expect("the old route resolves");
	assert!(new.poll_requested(&kio::Waiter::noop()).is_pending());

	drop(old);
	assert_eq!(announced.expect_next_restarted("pool/job-0").await.hops, hops(&[10]));

	let pending = consumer.request("pool/job-0", None);
	let request = queued(&new).await;
	let second = broadcast::Info::new().produce();
	request.serve(&second);
	let replaced = pending.await.expect("the replacement resolves");
	assert!(!replaced.is_clone(&resolved));
}

/// A peer route that arrives after an equally ranked one in use never displaces it,
/// whichever hashes lower: neither between the identities two sessions minted for one
/// broadcast (moq-lite-06 carries none), nor between two chains of one named identity.
/// It takes over only when the route in use leaves or ranks worse, and keeps the tie
/// when that one recovers.
#[kio::test]
#[cfg(feature = "async")]
async fn an_equal_route_keeps_the_one_in_use() {
	for minted in [true, false] {
		let named = identity();
		for job in 0..16 {
			let path = format!("pool/job-{job}");
			let producer = Config {
				update_hold: Duration::ZERO,
				..Config::from(origin(1))
			}
			.produce();
			let consumer = producer.consume();
			let mut announced = consumer.routes();
			let peer = producer.clone().with_link(Link::Peer);
			let identities = match minted {
				true => [crate::identity::minted(), crate::identity::minted()],
				false => [named.clone(), named.clone()],
			};
			let route = |hop: u64| {
				let identity = identities[usize::from(hop == 11)].clone();
				RouteInfo::new().with_identity(identity, 0).with_hops(hops(&[hop]))
			};
			let resolved = || {
				let table = producer.shared.read();
				let path = Path::new(&path).unwrap();
				let entry = table.best_route(&path, Horizon::default(), &HashSet::new(), |_| true);
				entry.map(|entry| entry.hops.clone())
			};

			let first = peer.forward(path.as_str(), route(10)).unwrap();
			assert_eq!(announced.expect_next_active(path.as_str()).await.hops, hops(&[10]));
			let second = peer.forward(path.as_str(), route(11)).unwrap();
			announced.assert_next_wait();
			assert_eq!(resolved(), Some(hops(&[10])), "{path}: the later route took requests");

			// The one in use ranks worse: the other takes over, and keeps the tie once
			// the first recovers.
			first.update(route(10).with_cost(2)).unwrap();
			let moved = announced.expect_next().await;
			assert_eq!(moved.announce.route.hops, hops(&[11]), "{path}: {moved:?}");
			first.update(route(10)).unwrap();
			announced.assert_next_wait();
			assert_eq!(
				resolved(),
				Some(hops(&[11])),
				"{path}: the recovered route took requests"
			);

			drop(second);
			assert_eq!(announced.expect_next().await.announce.route.hops, hops(&[10]));
			drop(first);
		}
	}
}

/// Claims of one prefix filed at different depths tie as one tier: the one announced
/// first keeps a path beneath both, whichever filing it has, and one announced again
/// ranks as newly arrived, as `js/net`'s `compareTie` has it.
#[kio::test]
#[cfg(feature = "async")]
async fn an_equal_claim_filed_elsewhere_keeps_the_one_in_use() {
	let named = identity();
	let route = |hop: u64, above: u8| {
		RouteInfo::new()
			.with_identity(named.clone(), 0)
			.with_hops(hops(&[hop]))
			.with_lane(Lane {
				above,
				..Lane::default()
			})
	};
	// Hop 10 is filed at `src/a` a level above its own prefix, hop 11 at `src`.
	let filing = |hop: u64| match hop {
		10 => ("src/a", route(10, 1)),
		_ => ("src", route(11, 0)),
	};
	for (first, second) in [(10, 11), (11, 10)] {
		let producer = Config {
			update_hold: Duration::ZERO,
			..Config::from(origin(1))
		}
		.produce();
		let peer = producer.clone().with_link(Link::Peer);
		let resolved = || {
			let table = producer.shared.read();
			let path = Path::new("src/a/b").unwrap();
			let entry = table.best_route(&path, Horizon::default(), &HashSet::new(), |_| true);
			entry.map(|entry| entry.hops.clone())
		};
		let forward = |hop| {
			let (prefix, route) = filing(hop);
			peer.forward(prefix, route).unwrap()
		};
		let held = forward(first);
		let _later = forward(second);
		assert_eq!(resolved(), Some(hops(&[first])), "the later claim took requests");
		drop(held);
		assert_eq!(resolved(), Some(hops(&[second])));
		let _again = forward(first);
		assert_eq!(
			resolved(),
			Some(hops(&[second])),
			"the claim announced again took requests"
		);
	}
}

/// A publisher that restarts while its old session lingers announces its own path under
/// a new first hop. The restart takes over at once whichever chain hashes lower, so new
/// requests never wait on the old session.
#[kio::test]
#[cfg(feature = "async")]
async fn an_equal_cost_local_replacement_takes_over_at_once() {
	for (old_hop, new_hop) in [(11, 10), (10, 11)] {
		let producer = Config {
			update_hold: Duration::ZERO,
			..Config::from(origin(1))
		}
		.produce();
		let consumer = producer.consume();
		let mut announced = consumer.routes();
		let _old = producer
			.forward("pool/job-0", RouteInfo::new().with_hops(hops(&[old_hop])))
			.unwrap();
		announced.expect_next_active("pool/job-0").await;

		let new = producer
			.forward("pool/job-0", RouteInfo::new().with_hops(hops(&[new_hop])))
			.unwrap();
		assert_eq!(
			announced.expect_next_restarted("pool/job-0").await.hops,
			hops(&[new_hop])
		);

		let pending = consumer.request("pool/job-0", None);
		queued(&new).await.serve(broadcast::Info::new().produce());
		pending.await.expect("the replacement resolves");
	}
}

/// An origin delivering restarts at once, and a way to claim `prefix` with a
/// producer scoped to `scope`, from `hop` at `cost`.
#[cfg(feature = "async")]
fn scoped_pool() -> (Producer, impl Fn(&str, &str, u64, u64) -> Claim) {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let claims = producer.clone();
	let claim = move |prefix: &str, scope: &str, hop: u64, cost: u64| {
		claims
			.scope("", &scopes(&[scope]))
			.unwrap()
			.forward(prefix, RouteInfo::new().with_hops(hops(&[hop])).with_cost(cost))
			.unwrap()
	};
	(producer, claim)
}

/// Request `path` from `consumer` and have `server` answer it: the answer, and
/// the requester's broadcast.
#[cfg(feature = "async")]
async fn hold(consumer: &Consumer, path: &str, server: &Claim) -> (broadcast::Producer, broadcast::Consumer) {
	let pending = consumer.request(path, None);
	let answer = broadcast::Info::new().produce();
	queued(server).await.serve(&answer);
	(answer, pending.await.expect("the request resolves"))
}

/// Let the fronts react, then expect nothing more on `announced`.
#[cfg(feature = "async")]
async fn quiet(announced: &mut Routes) {
	for _ in 0..20 {
		kio::clock::sim::yield_now().await;
	}
	announced.assert_next_wait();
}

/// A route from before the request repricing to win both the prefix and the held
/// path restarts the prefix once: the cursor's own switch covers the move.
#[kio::test]
#[cfg(feature = "async")]
async fn a_repriced_route_taking_a_held_path_restarts_once() {
	let (producer, claim) = scoped_pool();
	let consumer = producer.consume();
	let a = claim("room", "room", 10, 5);
	let b = claim("room", "room", 11, 9);
	let mut announced = consumer.routes();
	assert_eq!(announced.expect_next_active("room").await.cost, Cost::new(5));
	let _sticky = hold(&consumer, "room/job", &a).await;

	b.update(RouteInfo::new().with_hops(hops(&[11])).with_cost(3)).unwrap();
	assert_eq!(announced.expect_next_restarted("room").await.cost, Cost::new(3));
	quiet(&mut announced).await;
}

#[kio::test]
async fn exclude_hides_routes_through_the_peer() {
	let producer = origin(1).produce();
	let _a = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[7])))
		.unwrap();

	let mut hidden = producer.consume().excluding(origin(7)).routes();
	hidden.assert_next_wait();

	let mut visible = producer.consume().excluding(origin(8)).routes();
	visible.expect_next_active("room").await;
}

#[kio::test]
async fn exclude_matches_via_when_the_chain_is_anonymous() {
	let producer = origin(1).produce();
	let assigned = origin(777);
	let _echoed = producer
		.announce("echoed", RouteInfo::new().with_hops(hops(&[0])).with_via(assigned))
		.unwrap();
	let _local = producer
		.announce("local", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();

	let mut hidden = producer.consume().excluding(assigned).routes();
	hidden.expect_next_active("local").await;
	hidden.assert_next_wait();
}

#[kio::test]
async fn anonymous_route_loses_to_identified_at_any_cost() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let _anonymous = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[0])).with_cost(1))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert!(route.is_anonymous());
	assert_eq!(route.cost, Cost::new(1));

	let _identified = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[10])).with_cost(5))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert!(!route.is_anonymous());
	assert_eq!(route.cost, Cost::new(5));
}

#[kio::test]
async fn a_lite07_claims_carried_chain_does_not_rank_it() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let _native = producer
		.announce(
			"room",
			RouteInfo::new()
				.with_hops(hops(&[10]))
				.with_cost(5)
				.with_node(Some(node_id(10))),
		)
		.unwrap();
	announced.expect_next_active("room").await;

	let _carried = producer
		.announce(
			"room",
			RouteInfo::new()
				.with_hops(hops(&[0, 7, 20]))
				.with_cost(1)
				.with_node(Some(node_id(20))),
		)
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert_eq!(route.cost, Cost::new(1));
}

#[kio::test]
async fn anonymous_routes_order_by_cost() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let expensive = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[0])).with_cost(5))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert_eq!(route.cost, Cost::new(5));

	let _cheap = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[0, 7])).with_cost(1))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert!(route.is_anonymous());
	assert_eq!(route.cost, Cost::new(1));

	drop(expensive);
	announced.assert_next_wait();
}

#[kio::test]
async fn anonymous_chain_from_identified_peer_still_ranks_last() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let _anonymous = producer
		.announce(
			"room",
			RouteInfo::new()
				.with_hops(hops(&[0, 7]))
				.with_cost(1)
				.with_via(origin(7)),
		)
		.unwrap();
	announced.expect_next_active("room").await;

	let _identified = producer
		.announce("room", RouteInfo::new().with_hops(hops(&[10, 20])).with_cost(5))
		.unwrap();
	let route = announced.expect_next_active("room").await;
	assert!(!route.is_anonymous());
	assert_eq!(route.cost, Cost::new(5));
}

#[kio::test]
#[cfg(feature = "async")]
async fn request_prefers_identified_over_cheaper_anonymous() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let anonymous = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[0])).with_cost(1))
		.unwrap();
	let identified = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])).with_cost(5))
		.unwrap();

	let _pending = consumer.request("room/alice", None);
	let request = queued(&identified).await;
	assert_eq!(request.path().as_str(), "room/alice");
	assert!(
		anonymous.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the cheaper anonymous route must not serve"
	);
}

#[kio::test]
#[cfg(feature = "async")]
async fn request_avoids_a_demoted_link_even_when_cheaper() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let demoted = producer
		.clone()
		.with_priority(Priority::new(-1))
		.forward("room", RouteInfo::new().with_hops(hops(&[10])).with_cost(1))
		.unwrap();
	let unranked = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[11])).with_cost(5))
		.unwrap();

	let _pending = consumer.request("room/alice", None);
	let request = queued(&unranked).await;
	assert_eq!(request.path().as_str(), "room/alice");
	assert!(
		demoted.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the cheaper demoted link must not serve"
	);
}

/// A lite-07 route ranks by the lowest priority of any link on its path, so one that
/// crossed a demoted link further on loses to a dearer one that crossed none.
#[kio::test]
#[cfg(feature = "async")]
async fn request_avoids_a_path_through_a_demoted_link_even_when_cheaper() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let route = |node, priority, cost| {
		let lane = Lane {
			priority: Some(priority),
			..Lane::default()
		};
		RouteInfo::new()
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(lane)
			.with_cost(cost)
	};

	let demoted = producer.forward("room", route(10, -10, 1)).unwrap();
	let unranked = producer.forward("room", route(11, 0, 5)).unwrap();

	let _pending = consumer.request("room/alice", None);
	let request = queued(&unranked).await;
	assert_eq!(request.path().as_str(), "room/alice");
	assert!(
		demoted.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the cheaper path through a demoted link must not serve"
	);
}

/// The most specific claim wins whichever prefix shows it: a claim for `src` shown at
/// `src/a/b` is deeper in the table than one for `src/a` shown at its own prefix, yet
/// broader, so it must not take the request the more specific claim's publisher serves.
#[kio::test]
#[cfg(feature = "async")]
async fn request_prefers_the_more_specific_claim_whichever_prefix_shows_it() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let route = |node, above, cost| {
		RouteInfo::new()
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(Lane {
				above,
				..Lane::default()
			})
			.with_cost(cost)
	};

	let broad = producer.forward("src/a/b", route(10, 2, 1)).unwrap();
	let exact = producer.forward("src/a", route(11, 0, 5)).unwrap();

	let _pending = consumer.request("src/a/b/c", None);
	let request = queued(&exact).await;
	assert_eq!(request.path().as_str(), "src/a/b/c");
	assert!(
		broad.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the broader claim must not serve what a more specific one covers"
	);
}

/// A broadcast published here shadows what is beneath it, and so does it against a broader
/// claim shown at the same prefix: the broadcast refuses the request, and the request goes
/// no further than that refusal.
#[kio::test]
#[cfg(feature = "async")]
async fn a_broadcast_here_shadows_a_broader_claim_shown_at_its_prefix() {
	let producer = origin(1).produce();
	let _broad = producer
		.forward(
			"src/a",
			RouteInfo::new()
				.with_hops(hops(&[10]))
				.with_node(Some(node_id(10)))
				.with_lane(Lane {
					above: 1,
					..Lane::default()
				}),
		)
		.unwrap();
	let exact = producer.route("src/a", RouteOptions::default()).unwrap();
	exact.announce().unwrap();

	let table = producer.shared.read();
	let best = |path: &str| table.best_route(&Path::new(path).unwrap(), Horizon::default(), &HashSet::new(), |_| true);
	assert!(
		best("src/a/b").is_none(),
		"the broadcast at the prefix refuses what is beneath it"
	);
	assert!(best("src/a").is_some_and(|entry| entry.source.is_some()));
}

/// A broader claim shown at a prefix never supersedes the claim of that prefix: an identity's
/// higher epoch on a claim above the prefix is another claim's, so the announce stream
/// advertises what a request resolves to, the broadcast here.
#[kio::test]
#[cfg(feature = "async")]
async fn a_broader_claim_at_a_higher_epoch_does_not_supersede_the_exact_one() {
	// Updates are delivered at once: the hold is not what this checks.
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let mut announced = producer.consume().routes();
	let identity = crate::Identity::random();
	let _exact = producer
		.route("src/a", RouteOptions::default().with_identity(identity.clone(), 0))
		.unwrap();
	let first = announced.expect_next_active("src/a").await;
	assert_eq!(first.epoch, 0);

	let _broad = producer
		.forward(
			"src/a",
			RouteInfo::new()
				.with_identity(identity.clone(), 1)
				.with_hops(hops(&[10]))
				.with_node(Some(node_id(10)))
				.with_lane(Lane {
					above: 1,
					..Lane::default()
				}),
		)
		.unwrap();

	let table = producer.shared.read();
	let best = table
		.best_route(
			&Path::new("src/a").unwrap(),
			Horizon::default(),
			&HashSet::new(),
			|_| true,
		)
		.expect("the exact claim serves its own prefix");
	assert_eq!((best.epoch, best.lane.above), (0, 0));
	drop(table);
	assert!(
		announced.try_next().is_none(),
		"the broader claim at a higher epoch must not replace the exact one in the announcement"
	);
}

/// Claims of one prefix rank against each other wherever each is filed: a claim for `src`
/// filed at `src/a` (shown there, a level above) never takes `src/a/b` from a claim made
/// at `src` without being ranked against it. Its identity's higher epoch at `src`
/// supersedes it, and so does a live claim of another identity outrank it while it drains,
/// for a request and for an announce stream rooted beneath both.
#[kio::test]
#[cfg(feature = "async")]
async fn a_claim_filed_deeper_ranks_against_the_claim_of_its_prefix() {
	let route = |identity: &crate::Identity, epoch, node, above, draining| {
		RouteInfo::new()
			.with_identity(identity.clone(), epoch)
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(Lane {
				above,
				..Lane::default()
			})
			.with_draining(draining)
	};
	let (old, other) = (crate::Identity::random(), crate::Identity::random());
	for (deep, direct) in [(old.clone(), old.clone()), (old.clone(), other.clone())] {
		// Updates are delivered at once: the hold is not what this checks.
		let producer = Config {
			update_hold: Duration::ZERO,
			..Config::from(origin(1))
		}
		.produce();
		let consumer = producer.consume();
		let mut announced = consumer.scope("src/a", &Prefixes::all()).unwrap().covering().routes();
		let filed = producer.forward("src/a", route(&deep, 1, 10, 1, true)).unwrap();
		let made = producer.forward("src", route(&direct, 2, 11, 0, false)).unwrap();

		let _pending = consumer.request("src/a/b", None);
		let request = queued(&made).await;
		assert_eq!(request.path().as_str(), "src/a/b");
		assert!(
			filed.poll_requested(&kio::Waiter::noop()).is_pending(),
			"the claim filed deeper must not serve while it ranks below"
		);
		let mut last = None;
		while let Some(route) = announced.try_next() {
			last = Some(route);
		}
		let last = last.expect("the stream presents a claim at its root");
		assert_eq!(
			(last.announce.route.identity(), last.announce.route.epoch),
			(&direct, 2)
		);
	}
}

/// A follower of a path ranks a claim filed deeper against the claim of its prefix as a
/// request does, so a better claim of the tier filed shallower takes over.
#[kio::test]
#[cfg(feature = "async")]
async fn a_follower_takes_the_claim_a_request_resolves() {
	let route = |identity: &crate::Identity, node, above, draining| {
		RouteInfo::new()
			.with_identity(identity.clone(), 0)
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(Lane {
				above,
				..Lane::default()
			})
			.with_draining(draining)
	};
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let mut follow = consumer.path_routes("src/a/b").unwrap();
	let (deep, direct) = (crate::Identity::random(), crate::Identity::random());

	let _filed = producer.forward("src/a", route(&deep, 10, 1, true)).unwrap();
	let event = follow.next().await.expect("the origin is open");
	assert!(
		matches!(&event, RouteEvent { kind: RouteKind::Start, announce } if announce.route.identity() == &deep),
		"{event:?}"
	);

	let made = producer.forward("src", route(&direct, 11, 0, false)).unwrap();
	let event = kio::clock::timeout(Duration::from_secs(1), follow.next())
		.await
		.expect("the follower hears the takeover")
		.expect("the origin is open");
	assert!(
		matches!(&event, RouteEvent { kind: RouteKind::Restart, announce } if announce.route.identity() == &direct),
		"{event:?}"
	);
	let _pending = consumer.request("src/a/b", None);
	assert_eq!(queued(&made).await.path().as_str(), "src/a/b");
}

/// The identity a follower of `follow`'s path settles on, once it goes quiet.
#[cfg(feature = "async")]
async fn settled_on(follow: &mut Follow) -> Option<crate::Identity> {
	let mut serving = None;
	while let Ok(event) = kio::clock::timeout(Duration::from_secs(1), follow.next()).await {
		let event = event.expect("the origin is open");
		serving = match event.kind {
			RouteKind::End | RouteKind::Offline => None,
			_ => event.announce.route.identity.clone(),
		};
	}
	serving
}

#[cfg(feature = "async")]
fn claim_route(identity: &crate::Identity, node: u64, above: u8, cost: u64) -> RouteInfo {
	RouteInfo::new()
		.with_identity(identity.clone(), 0)
		.with_hops(hops(&[node]))
		.with_node(Some(node_id(node)))
		.with_lane(Lane {
			above,
			..Lane::default()
		})
		.with_cost(cost)
}

/// A claim whose producer may not serve the path never wins a follower of it, however cheap,
/// as it never wins a request.
#[kio::test]
#[cfg(feature = "async")]
async fn a_follower_skips_a_claim_excluded_from_the_path() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let mut follow = consumer.path_routes("src/a/b").unwrap();
	let (cheap, allowed) = (crate::Identity::random(), crate::Identity::random());
	let excluded = producer.exclude("src/a/b").unwrap();
	let _cheap = excluded.forward("src", claim_route(&cheap, 10, 0, 1)).unwrap();
	let filed = producer.forward("src/a", claim_route(&allowed, 11, 1, 5)).unwrap();
	assert_eq!(settled_on(&mut follow).await, Some(allowed));
	let _pending = consumer.request("src/a/b", None);
	assert_eq!(queued(&filed).await.path().as_str(), "src/a/b");
}

/// A broadcast published at a prefix serves only its own path, so a follower of a path beneath
/// it settles on the claim of the same tier that serves, as a request does.
#[kio::test]
#[cfg(feature = "async")]
async fn a_follower_skips_a_broadcast_that_cannot_serve_the_path() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let mut follow = consumer.path_routes("src/a/b").unwrap();
	let (published, claimed) = (crate::Identity::random(), crate::Identity::random());
	let _broadcast = producer
		.route("src", RouteOptions::default().with_identity(published, 0))
		.unwrap();
	let filed = producer.forward("src/a", claim_route(&claimed, 10, 1, 0)).unwrap();
	assert_eq!(settled_on(&mut follow).await, Some(claimed));
	let _pending = consumer.request("src/a/b", None);
	assert_eq!(queued(&filed).await.path().as_str(), "src/a/b");
}

/// A request pinned to an identity follows that identity's own routes, so a better claim of
/// another identity arriving with it, while discovery syncs, never ends the request.
#[kio::test]
#[cfg(feature = "async")]
async fn a_pinned_request_resolves_its_identity_under_a_better_claim() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let snapshot = producer.snapshot("src");
	let (pinned, other) = (crate::Identity::random(), crate::Identity::random());
	let pending = consumer.request("src/a/b", pinned.clone());
	let filed = producer.forward("src/a", claim_route(&pinned, 10, 1, 5)).unwrap();
	let _made = producer.forward("src", claim_route(&other, 11, 0, 1)).unwrap();
	drop(snapshot);
	let answer = async {
		let request = kio::clock::timeout(Duration::from_secs(1), queued(&filed))
			.await
			.expect("the pinned identity was never asked");
		assert_eq!(request.path().as_str(), "src/a/b");
		let source = broadcast::Info::new().produce();
		request.serve(&source);
		source
	};
	let (result, _source) =
		futures_util::future::join(kio::clock::timeout(Duration::from_secs(1), pending), answer).await;
	let resolved = result.expect("the pinned request never resolved").expect("resolves");
	assert_eq!(resolved.info().identity, Some(pinned));
}

/// Drive `pending` while `claim` hears its path and serves it, returning what it resolves.
#[cfg(feature = "async")]
async fn serve_through(
	claim: &Claim,
	path: &str,
	pending: impl std::future::Future<Output = Result<broadcast::Consumer, Error>>,
) -> broadcast::Consumer {
	let answer = async {
		let request = claim.requested().await.expect("the claim closed");
		assert_eq!(request.path().as_str(), path);
		let source = broadcast::Info::new().produce();
		request.serve(&source);
		source
	};
	let (result, _source) =
		futures_util::future::join(kio::clock::timeout(Duration::from_secs(1), pending), answer).await;
	result.expect("the request never resolved").expect("resolves")
}

/// A pin can use its own route even while a peer is still announcing alternatives.
#[kio::test]
#[cfg(feature = "async")]
async fn a_pinned_request_resolves_before_its_peers_sync() {
	let producer = origin(1).produce();
	let _snapshot = producer.clone().with_link(Link::Peer).snapshot("pipe");
	let claim = producer.claim("pipe/u", RouteOptions::default()).unwrap();
	let identity = claim.route().unwrap().identity.unwrap();
	let pending = producer.consume().request("pipe/u/job", identity.clone());
	let resolved = serve_through(&claim, "pipe/u/job", pending).await;
	assert_eq!(resolved.info().identity, Some(identity));
}

/// With no session still delivering its initial set, a request asks the claim covering it from
/// creation, before anything polls it: on an origin with no session, and once a session synced.
#[kio::test]
#[cfg(feature = "async")]
async fn a_synced_request_asks_at_creation() {
	for session in [false, true] {
		let producer = origin(1).produce();
		if session {
			drop(producer.clone().with_link(Link::Peer).snapshot("pipe"));
		}
		let claim = producer.claim("pipe/u", RouteOptions::default()).unwrap();
		// Never polled: the claim hears it from creation alone.
		let _pending = producer.consume().request("pipe/u/job", None);
		let request = claim.requested().await;
		let request = request.unwrap_or_else(|| panic!("the claim was not asked at creation (session: {session})"));
		assert_eq!(request.path().as_str(), "pipe/u/job");
	}
}

/// A request whose only route is a local claim waits out a covering session's initial set,
/// then asks that claim and resolves through it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_local_only_request_resolves_once_its_peers_sync() {
	let producer = origin(1).produce();
	let snapshot = producer.clone().with_link(Link::Peer).snapshot("pipe");
	let claim = producer.claim("pipe/u", RouteOptions::default()).unwrap();
	let mut pending = Box::pin(producer.consume().request("pipe/u/job", None));
	assert!((&mut pending).now_or_never().is_none());
	drop(snapshot);

	let resolved = serve_through(&claim, "pipe/u/job", pending).await;
	assert_eq!(resolved.info().identity, claim.route().unwrap().identity);
}

#[kio::test]
#[cfg(feature = "async")]
async fn follow_ranks_claims_after_sync() {
	for cheaper in [false, true] {
		let producer = origin(1).produce();
		let peer = producer.clone().with_link(Link::Peer);
		let snapshot = peer.snapshot("pipe");
		let local = producer
			.claim("pipe/u", RouteOptions::default().with_cost(1000))
			.unwrap();
		let mut following = producer.consume().follow("pipe/u/job", None).unwrap();
		let waiter = kio::Waiter::noop();
		assert!(
			kio::clock::timeout(Duration::from_secs(1), following.available())
				.await
				.is_err()
		);
		assert!(local.poll_requested(&waiter).is_pending());

		let remote = cheaper.then(|| {
			peer.forward("pipe/u", claim_route(&crate::Identity::random(), 2, 0, 1))
				.unwrap()
		});
		let winner = remote.as_ref().unwrap_or(&local);
		assert!(
			kio::clock::timeout(Duration::from_secs(1), following.available())
				.await
				.is_err()
		);
		assert!(winner.poll_requested(&waiter).is_pending());
		drop(snapshot);
		// Sync can arrive between a fetch polling availability and checking for a miss.
		assert!(following.poll_synced(&waiter).is_pending());
		let resolved = serve_through(winner, "pipe/u/job", async {
			Ok(following.available().await?.unwrap())
		})
		.await;
		assert_eq!(resolved.info().identity, winner.route().unwrap().identity);
		assert!(local.poll_requested(&waiter).is_pending());
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn follow_only_waits_for_initial_unpinned_sync() {
	let producer = origin(1).produce();
	let snapshot = producer.clone().with_link(Link::Peer).snapshot("pipe");
	let route = producer.route("pipe/job", RouteOptions::default()).unwrap();
	let consumer = producer.consume();
	let mut pinned = consumer.follow("pipe/job", route.identity()).unwrap();
	assert!(pinned.available().await.unwrap().is_some());
	drop(snapshot);
	let mut synced = consumer.follow("pipe/job", None).unwrap();
	let first = synced.available().await.unwrap().unwrap();
	let _later = producer.clone().with_link(Link::Peer).snapshot("pipe");
	drop(route);
	assert!(synced.available().await.unwrap().is_none());
	let next = producer.route("pipe/job", RouteOptions::default()).unwrap();
	assert_ne!(first.info().identity, Some(next.identity()));
	assert_eq!(
		synced.available().await.unwrap().unwrap().info().identity,
		Some(next.identity())
	);
}

/// An escaped `/` belongs to its segment, so a claim filed beneath a scope's escaped prefix
/// sits one segment below its own prefix, not two, and keeps that prefix's tier.
#[test]
fn a_filing_counts_an_escaped_slash_as_part_of_its_segment() {
	let mut scope = Prefixes::new();
	scope.insert(r"src/a\/b".parse().unwrap());
	let requested = Path::new("src").unwrap();
	assert_eq!(
		filed(&scope, &requested, |_| true),
		[(Path::new(r"src/a\/b").unwrap(), 1)]
	);
}

/// Filing reads only the scope's members beneath the requested path, and finds the same ones a
/// scan of every member does, over every pair drawn from one small tree with escapes and
/// near-sibling names that sort between a path and its children byte-wise.
#[test]
fn a_filing_finds_the_members_a_full_scan_does() {
	const PATHS: [&str; 10] = ["", "a", "a/b", r"a/b\/c", "a/b/c", "a!", "a!/b", "a0", "b", "b/a"];
	for requested in PATHS {
		let requested = Path::new(requested).unwrap();
		for picks in 0u32..1 << PATHS.len() {
			let scope: Prefixes = (PATHS.iter().enumerate())
				.filter(|(i, _)| picks & (1 << i) != 0)
				.map(|(_, prefix)| prefix.parse().unwrap())
				.collect();
			let scanned: Vec<(Path, u8)> = match scope.matches(requested.as_str()) {
				true => vec![(requested.clone(), 0)],
				false => (scope.iter())
					.filter_map(|prefix| Path::new(prefix.as_str()).ok())
					.filter(|prefix| prefix.has_prefix(&requested))
					.map(|prefix| {
						let below = (prefix.parts().count() - requested.parts().count()) as u8;
						(prefix, below)
					})
					.collect(),
			};
			assert_eq!(
				filed(&scope, &requested, |_| true),
				scanned,
				"{requested} under {scope:?}"
			);
		}
	}
}

/// Claims of one tier filed at different depths that tie through every rank hash on the path
/// a covering stream presents them at, as a request for that path does, so the stream
/// advertises what the request resolves to, for every pair of identities.
#[test]
fn a_covering_root_advertises_what_a_request_for_it_resolves() {
	let route = |name: &str, node, above| {
		RouteInfo::new()
			.with_identity(name.parse().unwrap(), 0)
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(Lane {
				above,
				..Lane::default()
			})
	};
	// A route entered here at the path skips the hash, so the claim filed at the root wins
	// whichever identity it carries; any other pair is settled by the hash on the root.
	for (link, i) in [Link::Peer, Link::Local]
		.into_iter()
		.flat_map(|link| (0..32).map(move |i| (link, i)))
	{
		let producer = Config {
			update_hold: Duration::ZERO,
			..Config::from(origin(1))
		}
		.produce();
		let mut announced = (producer.consume().scope("src/a", &Prefixes::all()).unwrap())
			.covering()
			.routes();
		let handle = producer.clone().with_link(link);
		let _made = handle.forward("src", route(&format!("made{i}"), 10, 0)).unwrap();
		let _filed = handle.forward("src/a", route(&format!("filed{i}"), 11, 1)).unwrap();

		let table = producer.shared.read();
		let resolved = table
			.best_route(
				&Path::new("src/a").unwrap(),
				Horizon::default(),
				&HashSet::new(),
				|_| true,
			)
			.map(|entry| entry.identity.clone());
		drop(table);
		let mut advertised = None;
		while let Some(event) = announced.try_next() {
			advertised = Some(event.announce.route.identity().clone());
		}
		assert_eq!(advertised, resolved, "{link:?} pair {i}");
		if link == Link::Local {
			assert_eq!(resolved, Some(format!("filed{i}").parse().unwrap()), "pair {i}");
		}
	}
}

/// A covering stream's root advertises the claim a request for the root takes, passing over a
/// cheaper one that cannot serve it. A broadcast published above the root serves only its own
/// path, so it ranks behind a tier-mate that serves. A claim whose producer excludes the root
/// is no candidate at all: it neither outranks a tier-mate, shadows a broader claim, nor
/// supersedes an older epoch of its identity.
#[test]
fn a_covering_root_passes_over_a_claim_that_cannot_serve_it() {
	#[derive(Debug, Clone, Copy)]
	enum Case {
		Broadcast,
		Excluded,
		ExcludedShadow,
		ExcludedEpoch,
	}
	let route = |identity: &crate::Identity, epoch, node, above, cost: u64| {
		RouteInfo::new()
			.with_identity(identity.clone(), epoch)
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(Lane {
				above,
				..Lane::default()
			})
			.with_cost(cost)
	};
	for case in [
		Case::Broadcast,
		Case::Excluded,
		Case::ExcludedShadow,
		Case::ExcludedEpoch,
	] {
		let producer = Config {
			update_hold: Duration::ZERO,
			..Config::from(origin(1))
		}
		.produce();
		let mut announced = (producer.consume().scope("src/a", &Prefixes::all()).unwrap())
			.covering()
			.routes();
		let (cheap, serving) = (crate::Identity::random(), crate::Identity::random());
		let excluded = producer.exclude("src/a").unwrap();
		let mut held = Vec::new();
		let mut broadcast = None;
		match case {
			Case::Broadcast => {
				let options = RouteOptions::default().with_identity(cheap.clone(), 0);
				broadcast = Some(producer.route("src", options).unwrap());
				held.push(producer.forward("src/a", route(&serving, 0, 11, 1, 5)).unwrap());
			}
			Case::Excluded => {
				held.push(excluded.forward("src", route(&cheap, 0, 10, 0, 0)).unwrap());
				held.push(producer.forward("src/a", route(&serving, 0, 11, 1, 5)).unwrap());
			}
			Case::ExcludedShadow => {
				held.push(excluded.forward("src", route(&cheap, 0, 10, 0, 0)).unwrap());
				held.push(producer.forward("", route(&serving, 0, 11, 0, 5)).unwrap());
			}
			Case::ExcludedEpoch => {
				held.push(excluded.forward("src", route(&serving, 2, 10, 0, 0)).unwrap());
				held.push(producer.forward("src/a", route(&serving, 1, 11, 1, 5)).unwrap());
			}
		}

		let table = producer.shared.read();
		let resolved = table
			.best_route(
				&Path::new("src/a").unwrap(),
				Horizon::default(),
				&HashSet::new(),
				|_| true,
			)
			.map(|entry| (entry.identity.clone(), entry.cost));
		drop(table);
		assert_eq!(resolved, Some((serving.clone(), Cost::from(5u64))), "{case:?}");
		let mut advertised = None;
		while let Some(event) = announced.try_next() {
			advertised = Some((event.announce.route.identity().clone(), event.announce.route.cost()));
		}
		assert_eq!(advertised, resolved, "{case:?}");
		drop((held, broadcast));
	}
}

/// A stream's row beneath its root ranks a route that serves its prefix ahead of a cheaper
/// one that serves nothing, whether the row was synced as the routes arrived or replayed
/// for a stream that started after them.
#[test]
fn a_row_ranks_a_serving_route_alike_synced_or_replayed() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let mut synced = producer.consume().routes();
	let (advertised, serving) = (crate::Identity::random(), crate::Identity::random());
	let route = |identity: &crate::Identity, node, cost: u64| {
		RouteInfo::new()
			.with_identity(identity.clone(), 0)
			.with_hops(hops(&[node]))
			.with_cost(cost)
	};
	let _advertised = producer.announce("src", route(&advertised, 10, 1)).unwrap();
	let _serving = producer.forward("src", route(&serving, 11, 5)).unwrap();
	let mut replayed = producer.consume().routes();
	let last = |announced: &mut Routes| {
		let mut last = None;
		while let Some(event) = announced.try_next() {
			last = Some(event.announce.route.identity().clone());
		}
		last
	};
	assert_eq!(last(&mut synced), Some(serving.clone()));
	assert_eq!(last(&mut replayed), Some(serving));
}

/// A draining route still reaches its origin, so it outranks one held unavailable,
/// however cheap: the held route may serve nothing.
#[kio::test]
#[cfg(feature = "async")]
async fn a_draining_route_outranks_an_unavailable_one() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let held = RouteInfo::new()
		.with_hops(hops(&[10]))
		.with_node(Some(node_id(10)))
		.with_lane(Lane {
			priority: Some(0),
			..Lane::default()
		})
		.with_available(false)
		.with_cost(1);
	let held = producer.forward("room", held).unwrap();
	let draining = producer
		.clone()
		.with_link(Link::Peer)
		.forward(
			"room",
			RouteInfo::new().with_hops(hops(&[11])).with_cost(5).with_draining(true),
		)
		.unwrap();

	let _pending = consumer.request("room/alice", None);
	let request = queued(&draining).await;
	assert_eq!(request.path().as_str(), "room/alice");
	assert!(
		held.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the unavailable route must not serve while a draining one reaches the origin"
	);
}

/// A route learned over an older version reaches the route node with its link priority
/// and its drain, so the claim this node announces for it ranks as the route does here.
/// A drain that changes nothing a reader sees still reaches the node, at once: the update
/// hold damps path hunting, which a drain is not, and a peer closing within the hold would
/// otherwise end the route before the node ever learned it drains.
#[test]
fn the_route_node_learns_a_bridged_routes_priority_and_drain() {
	use crate::route::relay;
	let config = Config::from(origin(1));
	assert!(!config.update_hold().is_zero());
	let producer = config.produce();
	let route = RouteInfo::new().with_hops(hops(&[10])).with_cost(3);
	let bridged = (producer.clone().with_link(Link::Peer))
		.with_priority(Priority::new(-5))
		.forward("room/alice", route)
		.unwrap();
	let stream = route_stream(&producer.route_node());
	let told = |stream: &crate::route::node::Stream| {
		std::iter::from_fn(|| stream.try_wire())
			.filter_map(|msg| match msg {
				relay::Msg::Announce { changes } => Some(changes),
				_ => None,
			})
			.flatten()
			.filter_map(|(_, change)| match change {
				relay::Change::Live(claim) => Some((claim.priority, claim.draining)),
				_ => None,
			})
			.last()
	};
	assert_eq!(told(&stream), Some((-5, false)));

	bridged.update(bridged.route().unwrap().with_draining(true)).unwrap();
	// Nothing polls this test's driver: `route_node` catches the feeder up.
	producer.route_node();
	stream.flush();
	assert_eq!(told(&stream), Some((-5, true)));
}

/// A restarted publisher's dead identity, held unavailable, never wins back the path from
/// its live replacement while the replacement's closest way moves to another session:
/// the old way is demoted before the session taking over serves the new one.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dead_identity_never_outranks_a_live_one_between_its_ways() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	let route = |identity: &crate::Identity, node, primary, available, cost| {
		RouteInfo::new()
			.with_identity(identity.clone(), 0)
			.with_hops(hops(&[node]))
			.with_node(Some(node_id(node)))
			.with_lane(Lane {
				primary,
				priority: Some(0),
				..Lane::default()
			})
			.with_available(available)
			.with_cost(cost)
	};
	let (dead, live) = (crate::Identity::random(), crate::Identity::random());

	// The dead identity is cheaper, and still the closest way to its own claim.
	let _dead = producer
		.forward("room/alice", route(&dead, 10, true, false, 1))
		.unwrap();
	let way = producer.forward("room/alice", route(&live, 11, true, true, 5)).unwrap();
	assert_eq!(announced.expect_next_active("room/alice").await.identity(), &live);

	way.update(route(&live, 11, false, true, 5)).unwrap();
	assert!(
		announced.try_next().is_none(),
		"the live identity's demoted way keeps the path"
	);
	let _pending = consumer.request("room/alice", None);
	let request = queued(&way).await;
	assert_eq!(request.path().as_str(), "room/alice");
}

/// One claim served through two sessions drains, goes unavailable, and recovers on each
/// as its session applies the change, in either order: the closest way keeps the path
/// throughout, so a reader sees the flags change at its cost and never a detour to the
/// dearer way and back.
#[kio::test]
async fn a_standby_never_outranks_its_closest_way_mid_change() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let showing = crate::Identity::random();
	let route = |primary, cost| {
		RouteInfo::new()
			.with_identity(showing.clone(), 0)
			.with_hops(hops(&[10]))
			.with_node(Some(node_id(10)))
			.with_lane(Lane {
				primary,
				priority: Some(0),
				lifecycle: 1,
				..Lane::default()
			})
			.with_cost(cost)
	};
	let closest = producer.forward("room/alice", route(true, 3)).unwrap();
	let standby = producer.forward("room/alice", route(false, 12)).unwrap();
	assert_eq!(announced.expect_next_active("room/alice").await.cost(), Cost::new(3));

	for (draining, available) in [(true, true), (true, false)] {
		closest
			.update(route(true, 3).with_draining(draining).with_available(available))
			.unwrap();
		let shown = announced.expect_next_active("room/alice").await;
		assert_eq!(
			(shown.cost(), shown.draining(), shown.available()),
			(Cost::new(3), draining, available),
			"the closest way changes in place"
		);
		standby
			.update(route(false, 12).with_draining(draining).with_available(available))
			.unwrap();
		announced.assert_next_wait();
	}

	// Heard again, the other way may recover first.
	standby.update(route(false, 12)).unwrap();
	announced.assert_next_wait();
	closest.update(route(true, 3)).unwrap();
	kio::clock::sleep(Config::default().update_hold * 2).await;
	let shown = announced.expect_next_active("room/alice").await;
	assert_eq!(
		(shown.cost(), shown.draining(), shown.available()),
		(Cost::new(3), false, true)
	);
	announced.assert_next_wait();
}

/// The closest way to one claim moves from session to session faster than they apply it: the
/// one in use hears it was replaced before its successor hears it is the closest, while a
/// dearer way replaced earlier has heard neither. A reader never moves onto the dearer way,
/// nor back onto an equal one it left, and moves once onto the successor.
#[kio::test]
async fn a_replaced_closest_way_never_outranks_a_cheaper_one() {
	let producer = origin(1).produce().with_link(Link::Peer);
	let mut announced = producer.consume().routes();
	let showing = crate::Identity::random();
	let route = |peer: u64, primary, turn, cost| {
		RouteInfo::new()
			.with_identity(showing.clone(), 0)
			.with_hops(hops(&[10]))
			.with_node(Some(node_id(10)))
			.with_peer_node(crate::NodeId::new(peer).unwrap())
			.with_lane(Lane {
				primary,
				turn,
				priority: Some(0),
				lifecycle: 1,
				..Lane::default()
			})
			.with_cost(cost)
	};
	// Filed first and so the oldest: nothing but its turn keeps it ahead of the equal one below.
	let used = producer.forward("room", route(1, true, 3, 2)).unwrap();
	let shown = announced.expect_next_active("room").await;
	assert_eq!((shown.cost(), shown.peer_node()), (Cost::new(2), crate::NodeId::new(1)));
	// Replaced at turn 2, and yet to hear.
	let dearer = producer.forward("room", route(2, true, 1, 3)).unwrap();
	// Replaced at turn 3, and has heard.
	let _left = producer.forward("room", route(3, false, 3, 2)).unwrap();
	announced.assert_next_wait();

	used.update(route(1, false, 4, 2)).unwrap();
	announced.assert_next_wait();

	let _successor = producer.forward("room", route(4, true, 4, 2)).unwrap();
	let shown = announced.expect_next_active("room").await;
	assert_eq!((shown.cost(), shown.peer_node()), (Cost::new(2), crate::NodeId::new(4)));
	dearer.update(route(2, false, 2, 3)).unwrap();
	announced.assert_next_wait();
}

/// A draining route ranks below every other eligible one, even on a preferred link
/// against a demoted one, whatever the costs say.
#[kio::test]
#[cfg(feature = "async")]
async fn request_avoids_a_draining_route_even_on_a_preferred_link() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let draining = producer
		.clone()
		.with_priority(Priority::new(1))
		.forward(
			"room",
			RouteInfo::new().with_hops(hops(&[10])).with_cost(1).with_draining(true),
		)
		.unwrap();
	let demoted = producer
		.clone()
		.with_priority(Priority::new(-1))
		.forward("room", RouteInfo::new().with_hops(hops(&[11])).with_cost(5))
		.unwrap();
	let _bob = consumer.request("room/bob", None);
	let request = queued(&demoted).await;
	assert_eq!(request.path().as_str(), "room/bob");
	assert!(
		draining.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the draining route must not serve"
	);
}

/// A reader sees the winner start and stop draining, each an update at the route's real
/// cost, so a caller can show a stale peer's routes, or ignore them.
#[kio::test]
async fn draining_reaches_readers() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let dynamic = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])).with_cost(3))
		.unwrap();
	assert!(!announced.expect_next_active("room").await.draining());
	dynamic.update(dynamic.route().unwrap().with_draining(true)).unwrap();
	// A drain is never held back.
	let route = announced.expect_next_active("room").await;
	assert_eq!((route.cost(), route.draining()), (Cost::new(3), true));

	dynamic.update(dynamic.route().unwrap().with_draining(false)).unwrap();
	kio::clock::sleep(Config::default().update_hold * 2).await;
	let route = announced.expect_next_active("room").await;
	assert_eq!((route.cost(), route.draining()), (Cost::new(3), false));
	announced.assert_next_wait();
}

#[kio::test]
async fn update_reprices_in_place() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let announcement = producer.announce("room", RouteInfo::new()).unwrap();
	announced.expect_next_active("room").await;

	announcement.update(RouteInfo::new().with_cost(9)).unwrap();
	let route = announced.expect_next_active("room").await;
	assert_eq!(route.cost, Cost::new(9));
}

/// Re-pricing from the current route keeps the identity, so it stays one broadcast.
#[kio::test]
async fn reprice_from_the_current_route_keeps_the_identity() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let dynamic = producer
		.forward("room", RouteInfo::new().with_identity(identity(), 0).with_cost(5))
		.unwrap();
	announced.expect_next_active("room").await;
	dynamic.update(dynamic.route().unwrap().with_cost(1)).unwrap();
	let route = announced.expect_next_active("room").await;
	assert_eq!((route.identity, route.cost), (Some(identity()), Cost::new(1)));
	assert_eq!(dynamic.route().unwrap().cost, Cost::new(1));

	let options = RouteOptions::hidden().with_identity(identity(), 0).with_cost(5);
	let broadcast = producer.route("lobby", options).unwrap();
	assert!(broadcast.route().is_none(), "not announced yet");
	broadcast.announce().unwrap();
	announced.expect_next_active("lobby").await;
	broadcast.set_cost(1).unwrap();
	let route = announced.expect_next_active("lobby").await;
	assert_eq!((route.identity, route.cost), (Some(identity()), Cost::new(1)));
	broadcast.withdraw();
	assert!(broadcast.route().is_none(), "withdrawn");
}

#[kio::test]
async fn retract_after_undelivered_reprice_still_delivered() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();

	let announcement = producer.announce("room", RouteInfo::new()).unwrap();
	announced.expect_next_active("room").await;

	// Reprice, then retract before the consumer observes the reprice: the
	// pending metadata update must not cancel the retraction the delivered
	// announce still owes.
	announcement.update(RouteInfo::new().with_cost(9)).unwrap();
	drop(announcement);
	announced.expect_next_ended("room").await;
	announced.assert_next_wait();
}

#[kio::test]
async fn scoped_cursor_advertises_most_specific_covering_route() {
	let producer = origin(1).produce();
	// Broad and cheap; narrow and expensive. Both present relative to a cursor
	// rooted below them, and the narrow one is what a request there resolves.
	let _broad = producer.announce("room", RouteInfo::new().with_cost(1)).unwrap();
	let _narrow = producer.announce("room/alice", RouteInfo::new().with_cost(9)).unwrap();

	let consumer = producer.consume().scope("room/alice", &Prefixes::all()).unwrap();
	let mut announced = consumer.routes();
	let route = announced.expect_next_active("").await;
	assert_eq!(route.cost, Cost::new(9));
	announced.assert_next_wait();
}

/// A broader route of another identity taking over a presented prefix from a lost one
/// is a restart: another identity serves the prefix, so it never goes offline.
#[kio::test]
async fn a_broader_route_taking_over_a_lost_one_restarts() {
	let producer = origin(1).produce();
	let _broad = producer.announce("room", RouteInfo::new()).unwrap();
	let exact = producer.forward("room/alice", RouteInfo::new()).unwrap();
	let mut announced = producer
		.consume()
		.scope("room/alice", &Prefixes::all())
		.unwrap()
		.covering()
		.routes();
	announced.expect_next_active("").await;

	drop(exact);
	announced.expect_next_restarted("").await;
	announced.assert_next_wait();
}

#[kio::test]
#[cfg(feature = "async")]
async fn restart_coalesced_keeps_the_lost_identity_offline() {
	let producer = origin(1).produce();
	let lost = producer.forward("room/alice", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	announced.expect_next_active("room/alice").await;

	// Another identity comes and is withdrawn before the next poll: the one
	// retraction delivered is the lost identity's.
	drop(lost);
	let other = producer.announce("room/alice", RouteInfo::new()).unwrap();
	drop(other);
	announced.expect_next_offline("room/alice").await;
}

/// A broader route taking over from a lost one, then withdrawn before the next poll,
/// retracts the identity the consumer holds as lost, not ended.
#[kio::test]
#[cfg(feature = "async")]
async fn a_broader_takeover_withdrawn_before_the_poll_keeps_the_lost_route_offline() {
	let producer = origin(1).produce();
	let broad = producer.announce("room", RouteInfo::new()).unwrap();
	let exact = producer.forward("room/alice", RouteInfo::new()).unwrap();
	let mut announced = producer
		.consume()
		.scope("room/alice", &Prefixes::all())
		.unwrap()
		.covering()
		.routes();
	let held = announced.expect_next_active("").await.identity().clone();

	drop(exact);
	drop(broad);
	match announced.expect_next().await {
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} => assert_eq!(announce.route.identity(), &held),
		other => panic!("should go offline: got {other:?}"),
	}
}

/// An identity already present taking over from a lost one, then withdrawn before the
/// next poll, retracts the identity the consumer holds as lost, not ended.
#[kio::test]
#[cfg(feature = "async")]
async fn a_present_takeover_withdrawn_before_the_poll_keeps_the_lost_identity_offline() {
	let producer = origin(1).produce();
	let lost = producer
		.forward("room/alice", RouteInfo::new().with_hops(hops(&[10])).with_cost(1))
		.unwrap();
	let mut announced = producer.consume().routes();
	let held = announced.expect_next_active("room/alice").await.identity().clone();
	let present = producer
		.announce("room/alice", RouteInfo::new().with_cost(100))
		.unwrap();
	announced.assert_next_wait();

	drop(lost);
	drop(present);
	match announced.expect_next().await {
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} => assert_eq!(announce.route.identity(), &held),
		other => panic!("should go offline: got {other:?}"),
	}
}

/// A cheaper route outranking the held one, then both lost before the next poll, retracts
/// the held identity as lost: neither publisher withdrew.
#[kio::test]
#[cfg(feature = "async")]
async fn an_outranked_route_lost_with_its_replacement_goes_offline() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let first: crate::Identity = "01900000-0000-7000-8000-000000000002".parse().unwrap();
	let held = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(first, 0)
				.with_hops(hops(&[10]))
				.with_cost(3),
		)
		.unwrap();
	let listed = announced.expect_next_active("room/alice").await.identity().clone();

	let cheaper = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[11]))
				.with_cost(1),
		)
		.unwrap();
	drop(held);
	drop(cheaper);
	match announced.expect_next().await {
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} => assert_eq!(announce.route.identity(), &listed),
		other => panic!("should go offline: got {other:?}"),
	}
}

/// A restart onto another identity and back before the next poll leaves the identity
/// the consumer holds: an update, never a restart to the same identity.
#[kio::test]
#[cfg(feature = "async")]
async fn restart_away_and_back_is_an_update() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let held: crate::Identity = "01900000-0000-7000-8000-000000000002".parse().unwrap();
	let _held = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(held.clone(), 0)
				.with_hops(hops(&[10]))
				.with_cost(3),
		)
		.unwrap();
	announced.expect_next_active("room/alice").await;

	let other = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[11]))
				.with_cost(1),
		)
		.unwrap();
	drop(other);
	match announced.expect_next().await {
		RouteEvent {
			kind: RouteKind::Update,
			announce,
		} => assert_eq!(announce.route.identity(), &held),
		other => panic!("should be an update: got {other:?}"),
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn follow_resolves_once_announced() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	// Asking before anything is announced parks instead of failing Unroutable.
	let mut following = consumer.follow("room/alice", None).unwrap();
	let mut resolving = Box::pin(following.available());
	assert!((&mut resolving).now_or_never().is_none());

	// Creating is not announcing: still parked.
	let broadcast = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	for _ in 0..20 {
		kio::clock::sim::yield_now().await;
	}
	assert!((&mut resolving).now_or_never().is_none());

	broadcast.announce().unwrap();
	let resolved = resolving.await.expect("resolves once announced").unwrap();
	assert_eq!(resolved.info().path.as_str(), "room/alice");
	drop(broadcast);
}

/// A local broadcast competes on its announced cost: a cheaper route at the
/// same path wins, for cursors and requests alike.
#[kio::test]
#[cfg(feature = "async")]
async fn cheaper_remote_route_beats_a_local_broadcast() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();

	let _local = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity(), 0).with_cost(5),
		)
		.unwrap();
	assert_eq!(announced.expect_next_active("room/alice").await.cost, Cost::new(5));

	let server = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(1),
		)
		.unwrap();
	let route = announced.expect_next_active("room/alice").await;
	assert_eq!(route.cost, Cost::new(1));
	assert_eq!(route.hops, hops(&[10]));

	// The request goes upstream rather than to the local broadcast.
	let pending = consumer.request("room/alice", None);
	let request = queued(&server).await;
	let upstream = broadcast::Info::new().produce();
	request.serve(&upstream);
	pending.await.expect("resolves through the cheaper route");
}

/// A resolved broadcast names the identity of the route it came through: a stable
/// one, or the one its publication minted.
#[kio::test]
#[cfg(feature = "async")]
async fn a_resolved_broadcast_carries_its_route_identity() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let _stable = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let minted = producer.route("room/bob", RouteOptions::default()).unwrap();

	let alice = consumer.request("room/alice", None).await.unwrap();
	assert_eq!(alice.info().identity, Some(identity()));
	let bob = consumer.request("room/bob", None).await.unwrap();
	let identity = minted.route().unwrap().identity;
	assert!(identity.is_some());
	assert_eq!(bob.info().identity, identity);
}

/// A cheaper route that appears after a front was minted takes the front over: it
/// carries the same identity, so a newcomer joins the front.
#[kio::test]
#[cfg(feature = "async")]
async fn cheaper_route_after_a_front_takes_it_over() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let _local = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity(), 0).with_cost(5),
		)
		.unwrap();
	let first = consumer.request("room/alice", None).await.expect("resolves locally");

	let server = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(1),
		)
		.unwrap();
	let request = queued(&server).await;
	let upstream = broadcast::Info::new().produce();
	request.serve(&upstream);

	let second = consumer.request("room/alice", None).await.expect("resolves");
	assert!(first.is_clone(&second), "the newcomer joins the front");
}

/// The next event, a datagram track's name prefixed `d:`.
#[cfg(feature = "async")]
async fn listed(tracks: &mut broadcast::Tracks) -> String {
	let named = |kind: broadcast::Kind, name: Arc<str>| match kind {
		broadcast::Kind::Track => name.to_string(),
		broadcast::Kind::Datagrams => format!("d:{name}"),
	};
	match tracks.next().await {
		Ok(Some(broadcast::TracksEvent::Added { name, info })) => format!("+{}", named(info.kind(), name)),
		Ok(Some(broadcast::TracksEvent::Removed { kind, name })) => format!("-{}", named(kind, name)),
		Ok(Some(broadcast::TracksEvent::Finished { kind, name })) => format!("~{}", named(kind, name)),
		Ok(Some(broadcast::TracksEvent::Synced)) => "synced".into(),
		Ok(None) => "end".into(),
		Err(err) => format!("error: {err}"),
	}
}

/// A front lists what its serving source lists, as it changes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_lists_its_source() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let source = producer.route("room/alice", RouteOptions::default()).unwrap();
	let video = source.broadcast().create_track("video", None).unwrap();

	let front = consumer.request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	assert_eq!(listed(&mut tracks).await, "+video");
	assert_eq!(listed(&mut tracks).await, "synced");

	let _audio = source.broadcast().create_track("audio", None).unwrap();
	assert_eq!(listed(&mut tracks).await, "+audio");
	let datagrams = source
		.broadcast()
		.create_datagrams("video", Default::default())
		.unwrap();
	assert_eq!(listed(&mut tracks).await, "+d:video");
	drop(video);
	assert_eq!(listed(&mut tracks).await, "-video");
	datagrams.finish();
	assert_eq!(listed(&mut tracks).await, "~d:video");

	drop(source);
	assert_eq!(listed(&mut tracks).await, "end");
}

/// A source closing right after its tracks finished, held or not, ends the front's
/// listing after those finishes, never ahead of them.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_forwards_the_finishes_before_its_source_closed() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let source = producer.route("room/alice", RouteOptions::default()).unwrap();
	let dropped = source.broadcast().create_track("dropped", None).unwrap();
	let held = source.broadcast().create_track("held", None).unwrap();
	let _live = source.broadcast().create_track("live", None).unwrap();

	let front = consumer.request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	for event in ["+dropped", "+held", "+live", "synced"] {
		assert_eq!(listed(&mut tracks).await, event);
	}

	let dropped = dropped.finish().unwrap();
	drop(dropped);
	let _held = held.finish().unwrap();
	source.broadcast().close();
	for event in ["~dropped", "~held", "end"] {
		assert_eq!(listed(&mut tracks).await, event);
	}
}

/// A source's handler ending its listing while the source stays, as a session does on
/// its peer's FIN before any retraction, ends the front's listing only once the source
/// closes and the front ends with it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_ends_its_listing_with_its_sources() {
	for failure in [None, Some(Error::Stream(crate::StreamError::Unroutable))] {
		listing_withdrawal(failure).await;
	}
}

#[cfg(feature = "async")]
async fn listing_withdrawal(failure: Option<Error>) {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let source = producer.route("room/alice", RouteOptions::default()).unwrap();
	let lister = source.broadcast().requests().lister().unwrap();
	lister.add("video", crate::track::Info::default()).unwrap();
	lister.synced();

	let front = consumer.request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	assert_eq!(listed(&mut tracks).await, "+video");
	assert_eq!(listed(&mut tracks).await, "synced");

	match failure {
		Some(err) => lister.abort(err),
		None => lister.end(),
	}
	kio::clock::sim::yield_now().await;
	assert!(
		tracks.poll_next(&kio::Waiter::noop()).is_pending(),
		"held until the source closes"
	);
	assert!(!front.is_closed(), "the listing's end is not the broadcast's");
	drop(source);
	assert_eq!(listed(&mut tracks).await, "end");
}

/// A serving source whose listing ends before it closes, as a session's does on its
/// peer's FIN ahead of the retraction, hands its readers to a same-identity standby
/// like any takeover: they see what differs, never the end.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_reconciles_a_failover_after_its_source_listing_ended() {
	for failure in [
		None,
		Some(Error::Stream(crate::StreamError::Unroutable)),
		Some(Error::Session(crate::SessionError::Cancel)),
	] {
		listing_failover(failure).await;
	}
}

#[cfg(feature = "async")]
async fn listing_failover(failure: Option<Error>) {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let serving = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity(), 0).with_cost(1),
		)
		.unwrap();
	let lister = serving.broadcast().requests().lister().unwrap();
	lister.add("a", crate::track::Info::default()).unwrap();
	lister.add("b", crate::track::Info::default()).unwrap();
	lister.synced();
	let standby = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(5),
		)
		.unwrap();

	let front = consumer.request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	assert_eq!(listed(&mut tracks).await, "+a");
	assert_eq!(listed(&mut tracks).await, "+b");
	assert_eq!(listed(&mut tracks).await, "synced");

	// Consume the listing failure before the route changes.
	match failure {
		Some(err) => lister.abort(err),
		None => lister.end(),
	}
	kio::clock::sim::yield_now().await;
	assert!(tracks.next().now_or_never().is_none());
	drop(serving);
	let upstream = broadcast::Info::new().produce();
	let answer = upstream.requests().lister().unwrap();
	answer.add("b", crate::track::Info::default()).unwrap();
	answer.add("c", crate::track::Info::default()).unwrap();
	queued(&standby).await.serve(&upstream);

	assert_eq!(listed(&mut tracks).await, "+c");
	assert!(tracks.next().now_or_never().is_none(), "a stays until sync");
	let mut joining = front.tracks().unwrap();
	for event in ["+a", "+b", "+c"] {
		assert_eq!(listed(&mut joining).await, event);
	}
	assert!(joining.next().now_or_never().is_none(), "partial inventory");

	answer.synced();
	assert_eq!(listed(&mut tracks).await, "-a");
	assert_eq!(listed(&mut joining).await, "-a");
	assert_eq!(listed(&mut joining).await, "synced");
	assert!(tracks.next().now_or_never().is_none(), "only one sync");
	assert!(!front.is_closed());
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_front_forwards_terminal_listing_errors() {
	let producer = origin(1).produce();
	let source = producer.route("room/alice", RouteOptions::default()).unwrap();
	let lister = source.broadcast().requests().lister().unwrap();
	let front = producer.consume().request("room/alice", None).await.unwrap();
	for code in [crate::StreamError::NotSupported, crate::StreamError::Unauthorized] {
		let mut tracks = front.tracks().unwrap();
		lister.synced();
		assert_eq!(listed(&mut tracks).await, "synced");
		let err = Error::Stream(code);
		lister.abort(err.clone());
		assert_eq!(listed(&mut tracks).await, format!("error: {err}"));
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_front_retries_a_listing_when_the_same_route_still_wins() {
	let producer = origin(1).produce();
	let source = producer.route("room/alice", RouteOptions::default()).unwrap();
	let lister = source.broadcast().requests().lister().unwrap();
	let front = producer.consume().request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	lister.add("a", crate::track::Info::default()).unwrap();
	lister.synced();
	assert_eq!(listed(&mut tracks).await, "+a");
	assert_eq!(listed(&mut tracks).await, "synced");
	lister.abort(Error::Session(crate::SessionError::Cancel));
	kio::clock::sim::yield_now().await;
	assert!(tracks.next().now_or_never().is_none());

	// Each abandoned inventory adds a different name. Only the last complete
	// inventory survives, even if the partial answer also listed one of its names.
	for (cost, name) in [(2, "b"), (3, "c")] {
		source.set_cost(cost).unwrap();
		lister.add("a", crate::track::Info::default()).unwrap();
		lister.add(name, crate::track::Info::default()).unwrap();
		assert_eq!(listed(&mut tracks).await, format!("+{name}"));
		lister.abort(Error::Stream(crate::StreamError::Unroutable));
		kio::clock::sim::yield_now().await;
		assert_eq!(listed(&mut tracks).now_or_never(), Some(format!("-{name}")));
	}
	let mut joining = front.tracks().unwrap();
	assert_eq!(listed(&mut joining).await, "+a");
	assert!(joining.next().now_or_never().is_none());
	source.set_cost(4).unwrap();
	lister.synced();
	assert_eq!(listed(&mut tracks).await, "-a");
	assert_eq!(listed(&mut joining).await, "-a");
	assert_eq!(listed(&mut joining).await, "synced");
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_stream_reset_retries_once_even_before_listing_sync() {
	let producer = origin(1).produce();
	let source = producer.route("room/alice", RouteOptions::default()).unwrap();
	let lister = source.broadcast().requests().lister().unwrap();
	let front = producer.consume().request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	lister.add("a", crate::track::Info::default()).unwrap();
	assert_eq!(listed(&mut tracks).await, "+a");
	lister.abort(Error::Stream(crate::StreamError::Cancel));
	kio::clock::sim::yield_now().await;
	assert!(lister.poll_wanted(&kio::Waiter::noop()).is_ready());
	assert_eq!(listed(&mut tracks).await, "-a");
	lister.add("b", crate::track::Info::default()).unwrap();
	lister.synced();
	assert_eq!(listed(&mut tracks).await, "+b");
	assert_eq!(listed(&mut tracks).await, "synced");

	// Sync restores the retry. A second reset without progress must surface.
	let reset = Error::Stream(crate::StreamError::Internal);
	lister.abort(reset.clone());
	kio::clock::sim::yield_now().await;
	assert!(lister.poll_wanted(&kio::Waiter::noop()).is_ready());
	lister.abort(reset.clone());
	kio::clock::sim::yield_now().await;
	assert_eq!(listed(&mut tracks).now_or_never(), Some(format!("error: {reset}")));
	assert!(lister.poll_unwanted(&kio::Waiter::noop()).is_ready());
}

/// A same-identity route taking the front over lists the same tracks: readers see
/// only what differs, once the new source's listing synced.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_reconciles_a_takeover() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let local = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity(), 0).with_cost(5),
		)
		.unwrap();
	let _a = local.broadcast().create_track("a", None).unwrap();
	let _b = local.broadcast().create_track("b", None).unwrap();

	let front = consumer.request("room/alice", None).await.unwrap();
	let mut tracks = front.tracks().unwrap();
	assert_eq!(listed(&mut tracks).await, "+a");
	assert_eq!(listed(&mut tracks).await, "+b");
	assert_eq!(listed(&mut tracks).await, "synced");

	let server = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(1),
		)
		.unwrap();
	let upstream = broadcast::Info::new().produce();
	let _b = upstream.create_track("b", None).unwrap();
	let _c = upstream.create_track("c", None).unwrap();
	queued(&server).await.serve(&upstream);

	assert_eq!(listed(&mut tracks).await, "+c");
	assert_eq!(listed(&mut tracks).await, "-a");
}

/// A path served on request through a covering prefix is not a broadcast anyone
/// announced, so it has nothing to list.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_through_a_covering_prefix_lists_nothing() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer.forward("room", RouteInfo::new()).unwrap();
	let pending = consumer.request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let _video = upstream.create_track("video", None).unwrap();
	queued(&server).await.serve(&upstream);
	let front = pending.await.unwrap();

	let mut tracks = front.tracks().unwrap();
	assert_eq!(
		listed(&mut tracks).await,
		format!("error: {}", Error::Stream(crate::StreamError::NotFound))
	);
}

/// A claim from a handle limited to exact paths is filed at the path it serves on request when
/// that lies beneath its prefix, but still names no broadcast there, so it has nothing to list.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_through_an_exact_claim_beneath_its_prefix_lists_nothing() {
	let layouts: [(&[&str], &str); 3] = [
		(&["room/a/b"], ""),
		(&["room/a/b"], "room"),
		(&["room", "room/a/b"], "room"),
	];
	for (exact, at) in layouts {
		let producer = origin(1).produce();
		let consumer = producer.consume();
		let handle = producer.scope_exact("", &exact_paths(exact)).unwrap();
		let server = handle.claim(at, RouteOptions::default()).unwrap();
		let pending = consumer.request("room/a/b", None);
		let upstream = broadcast::Info::new().produce();
		let _video = upstream.create_track("video", None).unwrap();
		queued(&server).await.serve(&upstream);
		let front = pending.await.unwrap();

		let mut tracks = front.tracks().unwrap();
		assert_eq!(
			listed(&mut tracks).await,
			format!("error: {}", Error::Stream(crate::StreamError::NotFound)),
			"exact {exact:?}, claim at {at:?}"
		);
	}
}

/// A claim a prefix scope clips to a path beneath it is filed at that path, as a route there, and
/// lists what it serves there.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_through_a_clipped_claim_lists_its_source() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let handle = producer.scope("", &scopes(&["room/a"])).unwrap();
	let server = handle.claim("room", RouteOptions::default()).unwrap();
	let pending = consumer.request("room/a", None);
	let upstream = broadcast::Info::new().produce();
	let _video = upstream.create_track("video", None).unwrap();
	queued(&server).await.serve(&upstream);
	let front = pending.await.unwrap();

	let mut tracks = front.tracks().unwrap();
	assert_eq!(listed(&mut tracks).await, "+video");
}

/// At equal cost the local broadcast wins even over a route with no hops of its
/// own, such as a later claim on this origin: locality is the tie-break after
/// cost, not the newest entry.
#[kio::test]
#[cfg(feature = "async")]
async fn local_broadcast_wins_a_tie_with_a_hopless_route() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let _local = producer.route("room/alice", RouteOptions::default()).unwrap();
	let server = producer.forward("room/alice", RouteInfo::new()).unwrap();

	// Were the claim to win, the request would park on its handler forever.
	let resolved = kio::clock::timeout(Duration::from_secs(1), consumer.request("room/alice", None))
		.await
		.expect("the newer hopless route won the tie")
		.expect("resolves");
	assert_eq!(resolved.info().path.as_str(), "room/alice");
	assert!(server.poll_requested(&kio::Waiter::noop()).is_pending());
}

/// Ingress announce stats count advertised intervals, not the broadcast's
/// lifetime: nothing while hidden, one per announce, none for a re-price.
#[kio::test]
async fn announce_stats_follow_the_advertisement() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce().with_stats(
		registry
			.tier(stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("root"))),
	);
	let announces = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Subscriber)
			.map(|(_, _, traffic)| (traffic.announces_started, traffic.announces_ended))
			.unwrap_or_default()
	};

	let broadcast = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	assert_eq!(announces(), (0, 0), "a hidden broadcast is not announced");
	broadcast.announce().unwrap();
	broadcast.set_cost(3).unwrap();
	assert_eq!(announces(), (1, 0), "a re-price is not another announce");
	broadcast.withdraw();
	assert_eq!(announces(), (1, 1));
	broadcast.announce().unwrap();
	drop(broadcast);
	assert_eq!(announces(), (2, 2));
}

/// Ingress timeliness samples a live timed track's complete frames: their bytes by
/// drift, one stall per pause of the publisher's broadcast however many tracks resume,
/// and a group starting below the newest timestamp of the group before it, which the track
/// refuses. An untimed track is left out.
#[kio::test]
async fn ingress_timeliness_samples_live_timed_frames() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce().with_stats(
		registry
			.tier(stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("root"))),
	);
	let route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let video = route
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let captions = route
		.broadcast()
		.create_track("captions", crate::track::Info::timed())
		.unwrap();
	let data = route.broadcast().create_track("data", None).unwrap();
	let ingress = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Subscriber)
			.map(|(_, _, traffic)| traffic)
			.unwrap_or_default()
	};
	let at = |ms| crate::Timestamp::from_millis(ms).unwrap();

	let mut first = video.append_group(Frame::new(at(0), b"key".as_ref())).unwrap();
	first.write_frame(Frame::new(at(500), b"delta".as_ref())).unwrap();
	first.finish().unwrap();
	captions
		.append_group(Frame::new(at(0), b"cc".as_ref()))
		.unwrap()
		.finish()
		.unwrap();
	let traffic = ingress();
	assert_eq!(traffic.drift.buckets()[0], 8 + 2, "on pace");
	assert_eq!((traffic.stalls, traffic.timestamp_regressions), (0, 0));

	// Nothing for 2 s, then a frame 1.5 s behind the best pace so far.
	kio::clock::sleep(Duration::from_secs(2)).await;
	let mut late = video.append_group(Frame::new(at(1000), b"late".as_ref())).unwrap();
	late.write_frame(Frame::new(at(1600), b"after".as_ref())).unwrap();
	late.finish().unwrap();
	captions
		.append_group(Frame::new(at(1000), b"cc".as_ref()))
		.unwrap()
		.finish()
		.unwrap();
	// A group starting below the newest timestamp of the group before it.
	assert!(video.append_group(Frame::new(at(1200), b"rew".as_ref())).is_err());
	// An untimed track samples nothing.
	let mut untimed = data
		.append_group(Frame::new(crate::Timestamp::unscaled(0), b"data".as_ref()))
		.unwrap();
	untimed
		.write_frame(Frame::new(crate::Timestamp::unscaled(0), b"more".as_ref()))
		.unwrap();
	untimed.finish().unwrap();

	let traffic = ingress();
	assert_eq!(traffic.drift.buckets()[0], 8 + 2);
	assert_eq!(traffic.drift.buckets()[5], 4 + 2, "1 s to 2 s late");
	assert_eq!(traffic.drift.total(), 3 + 5 + 4 + 5 + 2 + 2);
	assert_eq!(traffic.stalls, 1, "one pause of the broadcast");
	assert_eq!(traffic.timestamp_regressions, 1);
	assert_eq!(
		traffic.bytes,
		3 + 5 + 4 + 5 + 2 + 2 + 4 + 4,
		"the untimed track still counts its bytes"
	);
}

/// An ingress session's broadcast, and a readout of its ingress traffic.
fn timed_ingress(registry: &stats::Registry) -> (Route, impl Fn() -> stats::Traffic + '_) {
	let producer = origin(1).produce().with_stats(
		registry
			.tier(stats::Tier::default())
			.session(crate::stats::SessionInfo::new(crate::Path::from_static("root"))),
	);
	let route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let ingress = move || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.find(|(_, role, _)| *role == stats::Role::Subscriber)
			.map(|(_, _, traffic)| traffic)
			.unwrap_or_default()
	};
	(route, ingress)
}

/// A relay subscribes upstream only while it has viewers, so a gap while none of the
/// broadcast's tracks ingests is no stall: the next subscription starts afresh. A pause
/// while one ingests still is.
#[kio::test]
async fn ingress_stalls_count_only_while_a_track_ingests() {
	let registry = stats::Registry::new(stats::Config::new());
	let (route, ingress) = timed_ingress(&registry);
	let at = |ms| crate::Timestamp::from_millis(ms).unwrap();
	let subscribe = || {
		route
			.broadcast()
			.create_track("video", crate::track::Info::timed())
			.unwrap()
	};

	// A group of frames 40 ms apart, so the track is paced and its frames may end a stall.
	let paced = async |video: &crate::track::Producer, ms: u64| {
		let mut group = video.append_group(Frame::new(at(ms), b"key".as_ref())).unwrap();
		for delta in [40, 80] {
			kio::clock::sleep(Duration::from_millis(40)).await;
			group
				.write_frame(Frame::new(at(ms + delta), b"delta".as_ref()))
				.unwrap();
		}
		group.finish().unwrap();
	};

	let video = subscribe();
	paced(&video, 0).await;
	// The viewer leaves, and another arrives a minute later.
	drop(video);
	kio::clock::sleep(Duration::from_secs(60)).await;
	let video = subscribe();
	paced(&video, 60_000).await;
	assert_eq!(ingress().stalls, 0, "the publisher never stopped");

	kio::clock::sleep(Duration::from_secs(2)).await;
	paced(&video, 62_000).await;
	assert_eq!(ingress().stalls, 1, "a pause while the track ingests");
}

/// A frame its group refuses, here for its size, counts a regression if it goes
/// backwards, but sets no bar for the group after it.
#[kio::test]
async fn a_refused_frame_sets_no_bar_for_the_next_group() {
	let registry = stats::Registry::new(stats::Config::new());
	let (route, ingress) = timed_ingress(&registry);
	let at = |ms| crate::Timestamp::from_millis(ms).unwrap();
	let video = route
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();

	let mut first = video.append_group(Frame::new(at(0), b"key".as_ref())).unwrap();
	let oversized = vec![0u8; crate::model::group::MAX_CACHE_BYTES as usize + 1];
	first
		.write_frame(Frame::new(at(90_000), oversized))
		.expect_err("too large for the cache");
	first.finish().unwrap();
	video
		.append_group(Frame::new(at(40), b"next".as_ref()))
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(ingress().timestamp_regressions, 0);
}

/// A route node already fed by its driver still answers a new stream with the table as
/// it stands, including a claim announced since the driver last ran, whichever handle
/// created it: one scoped away from the claim, upstream, and hiding hidden
/// routes sees the whole table all the same.
#[test]
fn the_route_node_answers_with_the_table_as_it_stands() {
	let producer = origin(1).produce();
	(producer.clone().with_link(Link::Upstream).consume())
		.scope("elsewhere", &Prefixes::all())
		.unwrap()
		.with_hidden(false)
		.route_node();
	// Nothing polls this test's driver.
	let _shown = producer.announce("room/alice", RouteInfo::new()).unwrap();
	let stream = route_stream(&producer.route_node());
	assert!(
		route_changes(&stream)
			.iter()
			.any(|(path, live)| path.as_str() == "room/alice" && *live),
		"the new stream is told the announced claim"
	);
}

/// A route that takes a path over from another reaches the route node before the one
/// it replaces ends, so a peer reading the two apart sees the path restart, not end.
#[test]
fn a_takeover_tells_the_route_node_the_successor_first() {
	use crate::route::relay;
	let producer = origin(1).produce();
	let old = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	old.announce().unwrap();
	let stream = route_stream(&producer.route_node());
	while stream.try_wire().is_some() {}
	let gone = old.identity();
	let new = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	new.announce().unwrap();
	// Nothing polls this test's driver: each `route_node` catches the feeder up.
	producer.route_node();
	drop(old);
	producer.route_node();
	let changes: Vec<(Identity, bool)> = std::iter::from_fn(|| stream.try_wire())
		.filter_map(|msg| match msg {
			relay::Msg::Announce { changes } => Some(changes),
			_ => None,
		})
		.flatten()
		.map(|((_, identity), change)| (identity, matches!(change, relay::Change::Live(_))))
		.collect();
	assert_eq!(changes, [(new.identity(), true), (gone, false)]);
}

/// Feeding the route node counts nothing against the session whose handle created it.
#[test]
fn the_route_node_counts_nothing_against_its_creator() {
	let registry = stats::Registry::new(stats::Config::new());
	let session = registry
		.tier(stats::Tier::default())
		.session(crate::stats::SessionInfo::new(crate::Path::from_static("root")));
	let producer = origin(1).produce();
	let _shown = producer.announce("room/alice", RouteInfo::new()).unwrap();
	producer.consume().with_stats(session).route_node();
	assert!(
		registry.snapshot().traffic().is_empty(),
		"nothing was sent to the session"
	);
}

/// A stream the route node wakes may have its session polled inline, calling back
/// into the node, so no wake goes out under the feeder's lock or the node's: neither
/// when `route_node` catches the feeder up nor when the driver feeds it.
#[test]
fn the_route_node_wakes_its_streams_unlocked() {
	struct Reenter {
		consumer: Consumer,
		reentered: AtomicUsize,
		locked: AtomicBool,
	}
	impl Wake for Reenter {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			let feeder = self.consumer.shared.lock().route_node.clone().unwrap().1;
			// Re-entering a lock this thread holds would deadlock the test instead of failing it.
			if feeder.upgrade().unwrap().try_lock().is_err() {
				self.locked.store(true, Ordering::SeqCst);
				return;
			}
			self.consumer.route_node().me();
			self.reentered.fetch_add(1, Ordering::SeqCst);
		}
	}

	let (producer, mut driver) = Producer::new(Config::from(origin(1)));
	let stream = route_stream(&producer.route_node());
	let reenter = Arc::new(Reenter {
		consumer: producer.consume(),
		reentered: AtomicUsize::new(0),
		locked: AtomicBool::new(false),
	});
	let waiter = kio::Waiter::new(Waker::from(reenter.clone()));
	let park = || {
		while stream.try_wire().is_some() {}
		assert!(stream.poll_wire(&waiter).is_pending());
	};

	park();
	let _alice = producer.announce("room/alice", RouteInfo::new()).unwrap();
	producer.route_node();
	assert!(
		!reenter.locked.load(Ordering::SeqCst),
		"catching up woke under the feeder's lock"
	);
	assert_eq!(
		reenter.reentered.load(Ordering::SeqCst),
		1,
		"catching up woke no stream"
	);

	driver.poll(Instant::ZERO, &kio::Waiter::noop()).unwrap();
	park();
	let _bob = producer.announce("room/bob", RouteInfo::new()).unwrap();
	driver.poll(Instant::ZERO, &kio::Waiter::noop()).unwrap();
	assert!(
		!reenter.locked.load(Ordering::SeqCst),
		"the driver woke under the feeder's lock"
	);
	assert_eq!(reenter.reentered.load(Ordering::SeqCst), 2, "the driver woke no stream");
}

/// At equal cost the local broadcast wins.
#[kio::test]
#[cfg(feature = "async")]
async fn local_broadcast_wins_a_cost_tie() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();

	let server = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(2),
		)
		.unwrap();
	announced.expect_next_active("room/alice").await;
	let _local = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity(), 0).with_cost(2),
		)
		.unwrap();
	assert!(announced.expect_next_active("room/alice").await.hops.is_empty());

	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	assert_eq!(resolved.info().path.as_str(), "room/alice");
	for _ in 0..20 {
		kio::clock::sim::yield_now().await;
	}
	assert!(server.poll_requested(&kio::Waiter::noop()).is_pending());
}

/// Unannouncing ends the front the origin served from the broadcast and
/// refuses new requests at once, even before the front acts on it.
#[kio::test]
#[cfg(feature = "async")]
async fn unannounce_ends_the_front() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");

	broadcast.withdraw();
	let err = consumer.request("room/alice", None).await.err().unwrap();
	assert!(
		matches!(err, Error::Stream(crate::StreamError::Unroutable)),
		"joined a retracted front: {err}"
	);
	settle(|| resolved.is_closed()).await;
	assert!(
		!broadcast.broadcast().consume().is_closed(),
		"the broadcast itself lives on"
	);

	// Announcing again serves a fresh front.
	broadcast.announce().unwrap();
	let again = consumer.request("room/alice", None).await.expect("resolves again");
	assert!(!again.is_clone(&resolved));
}

/// Ending a publication leaves a subscriber waiting on its track info in flight:
/// the source can still answer and finish the copy it already handed out.
#[kio::test]
#[cfg(feature = "async")]
async fn ending_a_publication_keeps_a_track_awaiting_its_info() {
	for close in [false, true] {
		for replacement in [false, true] {
			let producer = origin(1).produce();
			let consumer = producer.consume();

			let broadcast = producer
				.route(
					"room/alice",
					RouteOptions::default().with_identity(crate::Identity::random(), 0),
				)
				.unwrap();
			let mut dynamic = broadcast.broadcast().requests();
			let resolved = consumer.request("room/alice", None).await.expect("resolves");
			let track = resolved.track("video").unwrap();
			let mut subscribing = track.subscribe(crate::track::Subscription::default().prioritized(3));
			assert!((&mut subscribing).now_or_never().is_none());
			let request = kio::clock::timeout(Duration::from_secs(1), dynamic.requested_track())
				.await
				.expect("the front asked the source")
				.expect("request");
			let _replacement = replacement.then(|| {
				producer
					.forward(
						"room/alice",
						RouteInfo::new()
							.with_identity(crate::Identity::random(), 0)
							.with_hops(hops(&[10])),
					)
					.unwrap()
			});

			if close {
				broadcast.broadcast().close();
			} else {
				broadcast.withdraw();
			}
			settle(|| resolved.is_closed()).await;
			subscribing
				.update(crate::track::Subscription::default().prioritized(7))
				.unwrap();
			settle(|| {
				request
					.subscription()
					.is_some_and(|subscription| subscription.policy().priority == 7)
			})
			.await;

			let source = request.accept(crate::track::Info::timed());
			let mut group = source.append_next().unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"late".as_ref()))
				.unwrap();
			group.finish().unwrap();
			let source = source.finish().unwrap();

			let mut subscription = subscribing.await.expect("subscribe survives the retraction");
			assert_eq!(subscription.info(), source.info(), "the source's actual track info");
			let mut group = subscription.recv_group().await.unwrap().expect("the source's group");
			assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"late");
			assert!(matches!(subscription.recv_group().await, Ok(None)), "ends cleanly");
		}
	}
}

/// A front resolved through a served route, as a relay's upstream session serves
/// one: the upstream broadcast's track requests arrive on the returned handle.
#[cfg(feature = "async")]
async fn served_front() -> (Claim, broadcast::Producer, broadcast::Requests, broadcast::Consumer) {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer
		.forward("room/alice", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let dynamic = upstream.requests();
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	(server, upstream, dynamic, resolved)
}

/// A finished track stays readable from the front while it is read and for the
/// linger after, then leaves the broadcast so it stops pinning its cache: the next
/// reader asks the source afresh.
#[kio::test]
#[cfg(feature = "async")]
async fn finished_track_is_forgotten_after_the_linger() {
	let (_server, _upstream, mut dynamic, resolved) = served_front().await;

	let track = resolved.track("catalog").unwrap();
	let subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await });
	let request = kio::clock::timeout(Duration::from_secs(1), dynamic.requested_track())
		.await
		.expect("the front asked the source")
		.expect("request");
	let source = request.request_start(None).accept(crate::track::Info::timed());
	let mut group = source.create_empty(0u64.into()).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"snapshot".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let source = source.finish().unwrap();
	let mut subscription = subscribing.await.unwrap().expect("subscribe");
	assert_eq!(
		next_group(&mut subscription).await.unwrap().expect("the catalog").start,
		0
	);
	assert!(next_group(&mut subscription).await.unwrap().is_none());
	drop(subscription);
	drop(source);

	// Within the linger, a returning reader gets the finished track from the front.
	let mut subscription = resolved.track("catalog").unwrap().subscribe(None).await.unwrap();
	assert_eq!(
		next_group(&mut subscription).await.unwrap().expect("the catalog").start,
		0
	);
	assert!(next_group(&mut subscription).await.unwrap().is_none());
	drop(subscription);
	assert!(
		kio::clock::timeout(Duration::from_secs(1), dynamic.requested_track())
			.await
			.is_err(),
		"a finished track within the linger asked the source again"
	);

	// Paused time runs the front's earlier deadline before this sleep returns.
	kio::clock::sleep(track::IDLE_LINGER).await;

	let track = resolved.track("catalog").unwrap();
	let _subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await });
	kio::clock::timeout(Duration::from_secs(1), dynamic.requested_track())
		.await
		.expect("the finished track outlived the linger")
		.expect("request");
}

/// Every viewer session excludes a hop of its own that no route chain names, so
/// they all share the plain front instead of each minting one that outlives them
/// for as long as the route stands (#4799). Its tracks still go with the linger.
#[kio::test]
#[cfg(feature = "async")]
async fn viewer_sessions_share_the_plain_front() {
	let producer = origin(1).produce();
	// A prefix route, which resolves any path beneath it optimistically.
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let upstream = broadcast::Info::new().produce();
	let source = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	let mut group = source.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"live".as_ref()))
		.unwrap();

	let counts = || {
		let table = producer.shared.lock();
		let watches = table
			.routes
			.root
			.find(Path::from_static("room/alice").parts())
			.map_or(0, |node| node.watches.len());
		(table.fronts.len(), watches)
	};

	let mut first = None;
	let mut front = None;
	let mut budget = kio::coop::Budget::new(32);
	for viewer in 0..1000 {
		kio::wait(|waiter| budget.poll_yield(waiter)).await;
		let session = producer.consume().excluding(Hop::random());
		let pending = session.request("room/alice", None);
		if viewer == 0 {
			queued(&server).await.serve(&upstream);
		}
		let resolved = pending.await.expect("resolves");
		let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
		next_group(&mut subscription).await.unwrap().expect("the live group");
		drop(subscription);
		first.get_or_insert_with(counts);
		front = Some(resolved);
	}
	assert_eq!(first, Some((1, 1)), "one front and one watch for the first viewer");
	assert_eq!(counts(), (1, 1), "viewers minted fronts of their own");

	// The front outlives its viewers while the route stands, but not their track.
	let front = front.unwrap();
	assert_eq!(front.open_tracks(), 1, "the unread track lingers");
	kio::clock::sleep(track::IDLE_LINGER).await;
	settle(|| front.open_tracks() == 0).await;
}

/// A requester excluding a peer that a covering route passes through gets a front
/// of its own. Decided per request: a peer whose hop joins a chain after it joined
/// the plain front gets the filtered one on its next request.
#[kio::test]
#[cfg(feature = "async")]
async fn a_hop_in_a_chain_gets_its_own_front() {
	let producer = origin(1).produce();
	let _incumbent = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let fronts = || producer.shared.lock().fronts.len();

	let peer = producer.consume().excluding(origin(7));
	let _local = producer.consume().request("room/alice", None);
	let _peer = peer.request("room/alice", None);
	assert_eq!(fronts(), 1, "a hop no chain names excludes nothing");

	// The same publisher, now also reached through the peer.
	let _echo = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10, 7])))
		.unwrap();
	let _filtered = peer.request("room/alice", None);
	assert_eq!(fronts(), 2, "the peer still shares the plain front");
	let _viewer = producer.consume().excluding(origin(8)).request("room/alice", None);
	assert_eq!(fronts(), 2, "a viewer left the plain front");
}

/// A front ends once nothing reads it for the linger and nothing holds its
/// broadcast, rather than for as long as its route stands, and lets go of its source.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unread_front_ends_after_the_linger() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let upstream = broadcast::Info::new().produce();
	let source = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	let mut group = source.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"live".as_ref()))
		.unwrap();
	let fronts = || producer.shared.lock().fronts.len();

	let pending = consumer.request("room/alice", None);
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	next_group(&mut subscription).await.unwrap().expect("the live group");
	let front = resolved.weak();
	drop(subscription);
	drop(resolved);

	// Within the linger the unread track keeps its front for a returning reader.
	kio::clock::sleep(track::IDLE_LINGER / 2).await;
	assert_eq!(fronts(), 1);
	assert!(upstream.is_held(), "the front let go of its source early");

	kio::clock::sleep(track::IDLE_LINGER).await;
	settle(|| fronts() == 0).await;
	assert!(front.is_closed());
	assert!(!upstream.is_held(), "an ended front still holds its source");
}

/// A request racing a front's retirement never joins it as it ends: one that holds
/// the front before its driver looks keeps it, and one after mints a fresh front.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_racing_a_front_retiring_never_joins_it_ending() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let _broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let fronts = || producer.shared.lock().fronts.len();

	let first = consumer.request("room/alice", None).await.expect("resolves");
	let front = first.weak();
	drop(first);
	let again = consumer.request("room/alice", None).await.expect("joins in time");
	assert!(again.is_clone(&front.consume()), "a request in time keeps the front");

	drop(again);
	settle(|| front.is_closed()).await;
	assert_eq!(fronts(), 0, "a retired front left the table");
	let fresh = consumer.request("room/alice", None).await.expect("a fresh front");
	assert!(!fresh.is_closed());
	assert_eq!(fronts(), 1);
}

/// A track that ends while read is unread from then on, even with its reader still
/// holding it: the front sees it go unread once and lets it linger, rather than
/// keeping it read forever or spinning on it while it lingers ended and unread.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_ending_while_read_lets_its_front_retire() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let upstream = broadcast::Info::new().produce();
	let source = upstream.create_track("video", None).unwrap();
	let fronts = || producer.shared.lock().fronts.len();

	let pending = consumer.request("room/alice", None);
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let reader = resolved.track("video").unwrap().subscribe(None);
	settle(|| source.demand().is_wanted()).await;

	// The source refuses the track before delivering, which ends it for the reader.
	source.abort(Error::Stream(crate::StreamError::NotFound)).unwrap();
	drop(resolved);

	kio::clock::sleep(track::IDLE_LINGER).await;
	settle(|| fronts() == 0).await;
	drop(reader);
}

/// The filtered front a peer session gets for a chain through it goes once the peer
/// stops reading it, leaving the plain front its viewers share.
#[kio::test]
#[cfg(feature = "async")]
async fn a_peers_filtered_front_ends_once_unread() {
	let producer = origin(1).produce();
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	// The same publisher, also reached through the peer, at a price the plain front skips.
	let _echo = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10, 7])).with_cost(100))
		.unwrap();
	let upstream = broadcast::Info::new().produce();
	let source = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	let mut group = source.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"live".as_ref()))
		.unwrap();
	let fronts = || producer.shared.lock().fronts.len();

	let pending = producer.consume().request("room/alice", None);
	queued(&server).await.serve(&upstream);
	let _viewer = pending.await.expect("the plain front resolves");

	let peer = producer.consume().excluding(origin(7));
	let peered = peer.request("room/alice", None).await.expect("resolves");
	assert_eq!(fronts(), 2, "the peer has a front of its own");
	let mut subscription = peered.track("video").unwrap().subscribe(None).await.unwrap();
	next_group(&mut subscription).await.unwrap().expect("the live group");

	// The peer session closes.
	drop(subscription);
	drop(peered);
	drop(peer);
	kio::clock::sleep(track::IDLE_LINGER).await;
	settle(|| fronts() == 1).await;
}

/// The hairpin the per-request choice accepts ends on its own. A peer still on the
/// plain front when the only route left runs through it gets that route, but its own
/// view withdraws the path, so it stops serving the path back to us.
#[kio::test]
#[cfg(feature = "async")]
async fn a_hairpin_through_the_plain_front_is_withdrawn() {
	let producer = origin(1).produce();
	let peer = producer.consume().excluding(origin(7));
	let mut view = peer.routes();
	let incumbent = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
		)
		.unwrap();
	view.expect_next_active("room").await;

	let pending = peer.request("room/alice", None);
	let source = broadcast::Info::new().produce();
	queued(&incumbent).await.serve(&source);
	let resolved = pending.await.expect("resolves through the incumbent");

	// The same publisher, now also reached through the peer, outlives the incumbent.
	let echo = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10, 7])),
		)
		.unwrap();
	drop(incumbent);
	drop(source);

	let replacement = broadcast::Info::new().produce();
	queued(&echo).await.serve(&replacement);
	resolved.assert_not_closed();
	view.expect_next_offline("room").await;
}

/// A route that ends abruptly releases its open groups, and the next route may
/// deliver only the frames past the break. The reader mid-group carries on from
/// there, and a reader arriving afterwards fetches the whole group from that route:
/// whether the old route dies before the new one takes over (a reconnect) or after
/// (a cheaper route preempting it). A reader joining mid-outage gets it too, and the
/// reader already mid-group is not handed it a second time.
#[kio::test]
#[cfg(feature = "async")]
async fn a_takeover_serves_the_open_group_head_to_later_readers() {
	for dies_first in [true, false] {
		takeover_keeps_the_open_group_head(dies_first).await;
	}
}

#[cfg(feature = "async")]
async fn takeover_keeps_the_open_group_head(dies_first: bool) {
	let producer = origin(1).produce();
	let first_server = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(5),
		)
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let mut dynamic = upstream.requests();
	queued(&first_server).await.serve(&upstream);
	let resolved = pending.await.unwrap();

	#[cfg(feature = "async")]
	async fn read(group: &mut crate::group::Consumer) -> Vec<u8> {
		let frame = kio::clock::timeout(Duration::from_secs(1), group.read_frame())
			.await
			.expect("frame")
			.unwrap()
			.expect("group ended");
		frame.payload.to_vec()
	}

	// A reader is mid-way through the open group when the route changes.
	let track = resolved.track("log").unwrap();
	let subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await });
	let source = dynamic
		.requested_track()
		.await
		.unwrap()
		.accept(crate::track::Info::timed());
	let mut group = source.create_empty(0u64.into()).unwrap();
	group.write_frame(Frame::new(group.key_time(), b"a".as_ref())).unwrap();
	group.write_frame(Frame::new(group.key_time(), b"b".as_ref())).unwrap();
	let mut subscription = subscribing.await.unwrap().unwrap();
	let mut reading = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(read(&mut reading).await, b"a");
	assert_eq!(read(&mut reading).await, b"b");

	// Either the first route's session ends and reconnects, announcing the same route
	// afresh while the old one is still held, or a cheaper route preempts the live one.
	let mut first = Some((group, source, upstream, dynamic));
	let mut joining = None;
	if dies_first {
		drop(first.take());
		// The reader sees its route die and stalls. Polled in place: yielding would let
		// the front give up on a path with no route left before the replacement lands.
		assert!(futures_util::FutureExt::now_or_never(subscription.recv_group()).is_none());
		let track = resolved.track("log").unwrap();
		joining = Some(kio::clock::sim::spawn(async move {
			let mut joined = track.subscribe(None).await.unwrap();
			let group = joined.recv_group().await.unwrap().expect("track ended");
			(joined, group)
		}));
	}
	let cost = if dies_first { 5 } else { 0 };
	let replacement_server = producer
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(cost),
		)
		.unwrap();
	let replacement = broadcast::Info::new().produce();
	let mut replacement_dynamic = replacement.requests();
	queued(&replacement_server).await.serve(&replacement);
	let request = kio::clock::timeout(Duration::from_secs(1), replacement_dynamic.requested_track())
		.await
		.expect("the front asked the replacement")
		.unwrap();
	// The replacement serves the whole group to a fetch, frames still to come included.
	let fetches = request.requests();
	let fetched = Arc::new(std::sync::Mutex::new(Vec::<crate::group::Producer>::new()));
	let serving = fetched.clone();
	let _fetching = kio::clock::sim::spawn(async move {
		while let Ok(request) = fetches.requested_fill_group().await {
			let mut group = request
				.accept(crate::track::Info::timed())
				.unwrap()
				.expect("a fresh group");
			for frame in [b"a", b"b", b"c"] {
				group.write_frame(Frame::new(group.key_time(), frame.as_ref())).unwrap();
			}
			serving.lock().unwrap().push(group);
		}
	});
	let mut next = request.request_start(None).accept(crate::track::Info::timed());
	next.start_at(0).unwrap();
	let mut next_group = next.create_empty(0u64.into()).unwrap();
	next_group.start_at(2).unwrap();
	next_group
		.write_frame(Frame::new(next_group.key_time(), b"c".as_ref()))
		.unwrap();
	assert_eq!(read(&mut reading).await, b"c", "dies_first={dies_first}");

	// A preempted route still owns its open group: its writer and other readers carry
	// on, and its copy of the frame the replacement already wrote is a duplicate.
	if let Some((group, ..)) = &mut first {
		let mut independent = group.consume();
		group.write_frame(Frame::new(group.key_time(), b"c".as_ref())).unwrap();
		for expect in [b"a", b"b", b"c"] {
			assert_eq!(read(&mut independent).await, expect);
		}
	}
	drop(first);

	let track = resolved.track("log").unwrap();
	let mut later = kio::clock::timeout(Duration::from_secs(1), track.subscribe(None))
		.await
		.expect("subscribe")
		.unwrap();
	let mut late = kio::clock::timeout(Duration::from_secs(1), later.recv_group())
		.await
		.unwrap_or_else(|_| panic!("dies_first={dies_first}: the later reader never got the group"))
		.unwrap()
		.expect("track ended");
	assert_eq!(late.start, 0);
	for expect in [b"a", b"b", b"c"] {
		assert_eq!(read(&mut late).await, expect, "dies_first={dies_first}");
	}
	let mut joined = None;
	if let Some(joining) = joining {
		let (subscription, mut group) = kio::clock::timeout(Duration::from_secs(1), joining)
			.await
			.expect("the reader joining mid-outage never got the group")
			.unwrap();
		assert_eq!(group.start, 0);
		for expect in [b"a", b"b", b"c"] {
			assert_eq!(read(&mut group).await, expect);
		}
		joined = Some((subscription, group));
	}

	// The reader that was mid-group already has it.
	assert!(
		kio::clock::timeout(Duration::from_secs(1), subscription.recv_group())
			.await
			.is_err(),
		"dies_first={dies_first}: the group was handed out twice"
	);

	// The continuation still flows to both.
	next_group
		.write_frame(Frame::new(next_group.key_time(), b"d".as_ref()))
		.unwrap();
	for group in fetched.lock().unwrap().iter_mut() {
		group.write_frame(Frame::new(group.key_time(), b"d".as_ref())).unwrap();
	}
	assert_eq!(read(&mut reading).await, b"d");
	assert_eq!(read(&mut late).await, b"d");
	if let Some((_, group)) = &mut joined {
		assert_eq!(read(group).await, b"d");
	}
	next_group.finish().unwrap();
	drop((
		joined,
		reading,
		late,
		subscription,
		later,
		next,
		replacement,
		replacement_server,
		first_server,
	));
}

/// The same holds for a reader returning to a parked track: its warm cache
/// does not stand in for the copy it is waiting on.
#[kio::test]
#[cfg(feature = "async")]
async fn unannounce_keeps_a_returning_reader_awaiting_its_info() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let track = resolved.track("video").unwrap();
	let subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await });
	let request = kio::clock::timeout(Duration::from_secs(1), dynamic.requested_track())
		.await
		.expect("the front asked the source")
		.expect("request");
	let source = request.accept(crate::track::Info::timed());
	let mut group = source.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"cached".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut subscription = subscribing.await.unwrap().expect("subscribe");
	subscription.recv_group().await.unwrap().expect("the cached group");
	drop(subscription);

	// Parked: the source copy goes, the delivered group stays warm. The source
	// then tears its idle track down, so a returning reader asks it afresh.
	kio::clock::timeout(Duration::from_secs(1), source.demand().until(|wanted| !wanted))
		.await
		.expect("parked")
		.expect("source open");
	drop(source);
	let track = resolved.track("video").unwrap();
	let subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await });
	let request = kio::clock::timeout(Duration::from_secs(1), dynamic.requested_track())
		.await
		.expect("the front asked the source again")
		.expect("request");

	broadcast.withdraw();
	settle(|| resolved.is_closed()).await;

	// A fresh source copy numbers groups past what the cache already delivered.
	let source = request.accept(crate::track::Info::timed());
	let mut group = source.create_empty(1u64.into()).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"late".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let _source = source.finish().unwrap();

	let mut subscription = subscribing.await.unwrap().expect("subscribe survives the retraction");
	let mut payloads = Vec::new();
	while let Some(mut group) = subscription.recv_group().await.expect("ends cleanly") {
		payloads.push(group.read_frame().await.unwrap().unwrap().payload);
	}
	assert_eq!(payloads.last().map(|p| &p[..]), Some(&b"late"[..]));
}

/// Once a front observes a gap, a request after the route returns cannot join it while
/// its terminal actions are still being applied on another thread.
#[test]
fn a_request_after_a_gap_skips_the_front_already_ending() {
	let (producer, mut driver) = Producer::new(Config::default());
	let consumer = producer.consume();
	let publication = producer.route("room/alice", RouteOptions::default()).unwrap();
	let path = consumer.absolute("room/alice").unwrap();
	let key = (path.clone(), Horizon::default(), None);
	let broadcast = broadcast::Info::new().produce();
	let held = broadcast.consume();
	let (request, watch) = {
		let mut state = consumer.shared.lock();
		let selected = state
			.best_route(&path, Horizon::default(), &HashSet::new(), |_| true)
			.unwrap()
			.identity
			.clone();
		let request = kio::Producer::new(PendingFront::Selected(Incarnation(selected, 0)));
		state.fronts.insert(
			key,
			RemoteFront {
				request: request.clone(),
				broadcast: held.weak(),
			},
		);
		let watch = state.watch(&consumer.shared, &path);
		(request, watch)
	};
	let mut front = FrontServe::new(
		FrontTask {
			shared: consumer.shared.clone(),
			broadcast,
			path,
			horizon: Horizon::default(),
			pin: None,
			watch,
			request,
			timers: consumer.timers.clone(),
		},
		consumer.tasks.clone(),
	);
	let waiter = kio::Waiter::noop();
	assert!(kio::Task::poll(&mut front, &waiter).is_pending());
	let Poll::Ready(Ok(first)) = consumer
		.lookup(Path::new("room/alice").unwrap(), None)
		.into_inner()
		.poll_ok(&waiter)
	else {
		panic!("the first front did not resolve")
	};

	publication.withdraw();
	let ending = front.select();
	assert!(matches!(ending, Event::Selected { best: None, .. }));
	publication.announce().unwrap();
	let next = consumer.lookup(Path::new("room/alice").unwrap(), None).into_inner();
	assert!(next.poll_ok(&waiter).is_pending(), "joined the front already ending");

	front.events.push_back(ending);
	assert!(kio::Task::poll(&mut front, &waiter).is_ready());
	driver.poll(Instant::ZERO, &waiter).unwrap();
	let Poll::Ready(Ok(fresh)) = next.poll_ok(&waiter) else {
		panic!("the fresh front did not resolve")
	};
	assert!(!fresh.is_clone(&first));
	assert!(!fresh.is_closed());
	assert!(fresh.track("video").is_ok());
}

/// A re-announce that lands before the front acts on the retraction reuses
/// the same route entry, so the front carries on.
#[kio::test]
#[cfg(feature = "async")]
async fn reannounce_before_the_front_acts_keeps_it() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");

	broadcast.withdraw();
	broadcast.announce().unwrap();
	for _ in 0..20 {
		kio::clock::sim::yield_now().await;
	}
	assert!(!resolved.is_closed(), "the front ended across a reannouncement");
	let again = consumer.request("room/alice", None).await.expect("resolves");
	assert!(again.is_clone(&resolved));
}

#[kio::test]
#[cfg(feature = "async")]
async fn local_broadcast_resolves_once_announced() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	// Created but not announced: nobody can reach it, locally included.
	let broadcast = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	let err = consumer
		.request("room/alice", None)
		.now_or_never()
		.expect("unroutable is synchronous")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));

	broadcast.announce().unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	assert_eq!(resolved.info().path.as_str(), "room/alice");
	drop(broadcast);

	// Nothing covers an unknown path and no handler exists.
	let err = consumer
		.request("room/bob", None)
		.now_or_never()
		.expect("unroutable is synchronous")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));
}

#[kio::test]
async fn route_accepts_a_path_at_the_wire_limits() {
	let producer = origin(1).produce();
	let path = vec!["a"; Path::MAX_PARTS].join("/");
	let _broadcast = producer
		.route(path.as_str(), RouteOptions::hidden())
		.expect("max depth is allowed");
	let deeper = vec!["a"; Path::MAX_PARTS + 1].join("/");
	assert!(matches!(
		producer.route(deeper.as_str(), RouteOptions::hidden()),
		Err(Error::BoundsExceeded(_))
	));

	// The byte limit counts the root the producer joins on.
	let rooted = producer.scope("r", &Prefixes::all()).unwrap();
	let longest = "b".repeat(Path::MAX_BYTES - 2);
	let _long = rooted
		.route(longest.as_str(), RouteOptions::hidden())
		.expect("max length is allowed");
	let longer = "c".repeat(Path::MAX_BYTES - 1);
	assert!(matches!(
		rooted.route(longer.as_str(), RouteOptions::hidden()),
		Err(Error::BoundsExceeded(_))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn duplicate_routes_aggregate_until_the_last_leaves() {
	let producer = origin(1).produce();
	let first = producer.forward("live", RouteInfo::new().with_cost(3)).unwrap();
	let second = producer.forward("live", RouteInfo::new().with_cost(1)).unwrap();

	let mut announced = producer.consume().routes();
	let Some(Some(RouteEvent {
		kind: RouteKind::Start,
		announce: update,
	})) = announced.next().now_or_never()
	else {
		panic!("expected the announcement");
	};
	assert_eq!(update.prefix.as_str(), "live");
	assert_eq!(update.route.cost, Cost::new(1));
	announced.assert_next_wait();

	// Under another identity the survivor is another source.
	drop(second);
	assert_eq!(announced.expect_next_restarted("live").await.cost, Cost::new(3));

	drop(first);
	announced.expect_next_offline("live").await;
	announced.assert_next_wait();
}

#[kio::test]
async fn dynamic_may_cover_a_scope_but_disjoint_prefixes_are_refused() {
	let producer = origin(1).produce();
	let scoped = producer.scope("", &scopes(&["room"])).unwrap();
	let _broad = scoped
		.forward("", RouteInfo::new())
		.expect("an overlapping prefix is accepted");

	let _ok = scoped
		.forward("room/alice", RouteInfo::new())
		.expect("a contained prefix is accepted");
	assert!(matches!(
		scoped.forward("other", RouteInfo::new()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn forward_keeps_its_producer_scope() {
	let producer = origin(1).produce();
	let scoped = producer.scope("", &scopes(&["room/chat"])).unwrap();
	let dynamic = scoped.forward("", RouteInfo::new()).unwrap();

	let mut matching = producer
		.consume()
		.scope("", &scopes(&["room/chat"]))
		.unwrap()
		.covering()
		.routes();
	// Filed at its grant, beneath the prefix it claims.
	assert_eq!(matching.expect_next_active("room/chat").await.lane.above, 2);
	let mut outside = producer
		.consume()
		.scope("", &scopes(&["room/video"]))
		.unwrap()
		.covering()
		.routes();
	outside.assert_next_wait();

	let refused = producer
		.consume()
		.request("room/video", None)
		.now_or_never()
		.expect("an out-of-scope request must be refused synchronously");
	assert!(matches!(refused, Err(Error::Stream(crate::StreamError::Unroutable))));
	assert!(dynamic.requested().now_or_never().is_none());

	let _pending = producer.consume().request("room/chat", None);
	let request = queued(&dynamic).await;
	assert_eq!(request.path().as_str(), "room/chat");
}

#[kio::test]
async fn scoped_cursor_selects_among_the_routes_it_can_see() {
	let producer = origin(1).produce();
	let scoped = |prefix: &str| producer.scope("", &scopes(&[prefix])).unwrap();
	let _chat = scoped("room/chat").forward("", RouteInfo::new().with_cost(1)).unwrap();
	let _video = scoped("room/video").forward("", RouteInfo::new().with_cost(5)).unwrap();

	let mut video = producer
		.consume()
		.scope("", &scopes(&["room/video"]))
		.unwrap()
		.covering()
		.routes();
	// Each claim is filed at its grant, so the cursor sees the one filed within its scope.
	assert_eq!(video.expect_next_active("room/video").await.cost, Cost::new(5));
}

#[kio::test]
#[cfg(feature = "async")]
async fn route_changes_preserve_each_cursors_visible_winner() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut all = consumer.clone().routes();
	let mut excluded = consumer.clone().excluding(origin(7)).routes();
	let mut video = consumer
		.clone()
		.scope("", &scopes(&["room/live/video"]))
		.unwrap()
		.covering()
		.routes();
	let mut rooted = consumer.scope("room/live", &Prefixes::all()).unwrap().routes();

	// Each claim of `room/live` is filed at its own grant, so each cursor sees only those
	// within its scope and horizon.
	let chat = producer
		.scope("", &scopes(&["room/live/chat"]))
		.unwrap()
		.forward("room/live", RouteInfo::new().with_hops(hops(&[7])).with_cost(1))
		.unwrap();
	assert_eq!(all.expect_next_active("room/live/chat").await.cost, Cost::new(1));
	assert_eq!(rooted.expect_next_active("chat").await.cost, Cost::new(1));
	excluded.assert_next_wait();
	video.assert_next_wait();

	let video_route = producer
		.scope("", &scopes(&["room/live/video"]))
		.unwrap()
		.forward("room/live", RouteInfo::new().with_hops(hops(&[8])).with_cost(5))
		.unwrap();
	assert_eq!(all.expect_next_active("room/live/video").await.cost, Cost::new(5));
	assert_eq!(rooted.expect_next_active("video").await.cost, Cost::new(5));
	assert_eq!(excluded.expect_next_active("room/live/video").await.cost, Cost::new(5));
	assert_eq!(video.expect_next_active("room/live/video").await.cost, Cost::new(5));

	chat.update(RouteInfo::new().with_hops(hops(&[7])).with_cost(9))
		.unwrap();
	assert_eq!(all.expect_next_active("room/live/chat").await.cost, Cost::new(9));
	assert_eq!(rooted.expect_next_active("chat").await.cost, Cost::new(9));
	excluded.assert_next_wait();
	video.assert_next_wait();

	drop(video_route);
	all.expect_next_offline("room/live/video").await;
	rooted.expect_next_offline("video").await;
	excluded.expect_next_offline("room/live/video").await;
	video.expect_next_offline("room/live/video").await;
}

#[kio::test]
#[cfg(feature = "async")]
async fn root_cursor_keeps_the_more_specific_covering_route() {
	let producer = origin(1).produce();
	let broad = producer.forward("room", RouteInfo::new().with_cost(1)).unwrap();
	let narrow = producer.forward("room/live", RouteInfo::new().with_cost(9)).unwrap();
	let mut announced = producer
		.consume()
		.scope("room/live/video", &Prefixes::all())
		.unwrap()
		.covering()
		.routes();
	assert_eq!(announced.expect_next_active("").await.cost, Cost::new(9));

	broad.update(RouteInfo::new().with_cost(0)).unwrap();
	announced.assert_next_wait();
	narrow.update(RouteInfo::new().with_cost(8)).unwrap();
	assert_eq!(announced.expect_next_active("").await.cost, Cost::new(8));
	drop(narrow);
	assert_eq!(announced.expect_next_active("").await.cost, Cost::new(0));
}

#[kio::test]
#[cfg(feature = "async")]
async fn dynamic_accepts_a_max_depth_prefix() {
	let producer = origin(1).produce();
	let path = (0..Path::MAX_PARTS)
		.map(|i| format!("s{i}"))
		.collect::<Vec<_>>()
		.join("/");
	let mut announced = producer.consume().routes();

	let dynamic = producer.forward(&path, RouteInfo::new()).expect("max depth is allowed");
	announced.expect_next_active(&path).await;

	let _pending = producer.consume().request(&path, None);
	let request = queued(&dynamic).await;
	assert_eq!(request.path().as_str(), path);
}

#[kio::test]
async fn dynamic_exclusion_skips_routes_through_the_subscriber() {
	let producer = origin(1).produce();
	let _server = producer
		.forward("live", RouteInfo::new().with_hops(hops(&[7])))
		.unwrap();

	let mut excluded = producer.consume().excluding(origin(7)).routes();
	excluded.assert_next_wait();

	let mut clean = producer.consume().excluding(origin(8)).routes();
	clean.expect_next_active("live").await;
}

/// The consumer is a `Stream` of the same updates as `next`.
#[kio::test]
#[cfg(feature = "async")]
async fn announce_consumer_is_a_stream() {
	use futures_util::StreamExt;
	let producer = origin(1).produce();
	let server = producer.forward("live", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	let mut next = || StreamExt::next(&mut announced).now_or_never();
	let Some(Some(RouteEvent {
		kind: RouteKind::Start,
		announce: update,
	})) = next()
	else {
		panic!("expected the replayed route");
	};
	assert_eq!(update.prefix.as_str(), "live");
	assert!(next().is_none());
	drop(server);
	assert!(matches!(
		next(),
		Some(Some(RouteEvent {
			kind: RouteKind::Offline,
			..
		}))
	));
}

#[kio::test]
async fn dynamic_retracts() {
	let producer = origin(1).produce();
	let server = producer.forward("live", RouteInfo::new()).unwrap();
	let mut announced = producer.consume().routes();
	announced.expect_next_active("live").await;

	drop(server);
	announced.expect_next_offline("live").await;
}

#[kio::test]
async fn local_broadcast_is_invisible_until_announced() {
	let producer = origin(1).produce();
	let mut local = producer.consume().routes();
	let mut peer = producer.consume().excluding(Hop::UNKNOWN).routes();
	let broadcast = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	local.assert_next_wait();
	peer.assert_next_wait();

	broadcast.announce().unwrap();
	local.expect_next_active("room/alice").await;
	peer.expect_next_active("room/alice").await;

	drop(broadcast);
	local.expect_next_ended("room/alice").await;
	peer.expect_next_ended("room/alice").await;
}

#[kio::test]
#[cfg(feature = "async")]
async fn served_route_materializes_on_demand() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let server = producer.claim("room", RouteOptions::default()).unwrap();

	let pending = consumer.request("room/alice", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "room/alice");

	let source = broadcast::Info::new().produce();
	request.serve(&source);

	let resolved = pending.await.expect("resolves");
	// The handle is named by what the requester asked for.
	assert_eq!(resolved.info().path.as_str(), "room/alice");

	// A repeat request shares the served broadcast instead of re-asking.
	let again = consumer.request("room/alice", None).await.expect("resolves");
	assert!(again.is_clone(&resolved));
}

/// What a session answers a peer asking for a path nothing serves: `NotFound` only when the
/// claim asked is a broadcast published here above it, `Unroutable` when no route covers the
/// path or another identity answers for it. A claim serves on demand, so it is asked first.
#[kio::test]
#[cfg(feature = "async")]
async fn a_peer_miss_is_not_found_only_beneath_its_own_broadcast() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let own_routes = consumer.clone().with_node(NodeFilter::Own);
	let ask = |from: &Consumer, path: &'static str, identity: Option<&crate::Identity>| {
		let lookup = from.lookup(Path::from_static(path), identity).into_inner();
		match lookup.poll_ok(&kio::Waiter::noop()) {
			Poll::Ready(Err(Error::Stream(err))) => Some(err),
			_ => None,
		}
	};
	let miss = |path, identity| ask(&consumer, path, identity);
	let source = producer.route("cam.hang", RouteOptions::hidden()).unwrap();
	let (own, other) = (source.identity().clone(), crate::Identity::random());
	const NESTED: &str = "cam.hang/transcode.hang";

	// An unannounced broadcast claims nothing.
	assert_eq!(miss(NESTED, None), Some(crate::StreamError::Unroutable));
	source.announce().unwrap();
	assert_eq!(miss(NESTED, None), Some(crate::StreamError::NotFound));
	assert_eq!(miss(NESTED, Some(&own)), Some(crate::StreamError::NotFound));
	assert_eq!(miss(NESTED, Some(&other)), Some(crate::StreamError::Unroutable));
	assert_eq!(miss("other.hang", None), Some(crate::StreamError::Unroutable));

	// Another identity takes the path, so one pinned to the broadcast above resolves it anew.
	let nested = producer.route(NESTED, RouteOptions::default()).unwrap();
	nested.announce().unwrap();
	assert_eq!(miss(NESTED, None), None);
	assert_eq!(miss(NESTED, Some(&own)), Some(crate::StreamError::Unroutable));
	drop(nested);
	assert_eq!(miss(NESTED, Some(&own)), Some(crate::StreamError::NotFound));

	// A request naming this node sees its own routes alone, but another node's nearer route is what
	// the peer should ask. A sibling claim of the same prefix never takes a refusal over.
	let nearer = producer.forward(NESTED, claim_route(&other, 10, 0, 5)).unwrap();
	assert_eq!(
		ask(&own_routes, NESTED, Some(&own)),
		Some(crate::StreamError::Unroutable)
	);
	drop(nearer);
	let sibling = producer.forward("cam.hang", claim_route(&other, 10, 0, 5)).unwrap();
	assert_eq!(ask(&own_routes, NESTED, Some(&own)), Some(crate::StreamError::NotFound));
	assert_eq!(miss(NESTED, Some(&own)), Some(crate::StreamError::NotFound));
	drop(sibling);

	// The exact limit is local: the peer is told a claim on everything beneath the broadcast.
	let exact = producer.scope_exact("", &exact_paths(&["mic.hang"])).unwrap();
	let mic = exact.route("mic.hang", RouteOptions::hidden()).unwrap();
	mic.announce().unwrap();
	let limited = mic.identity();
	assert_eq!(miss("mic.hang/a", Some(&limited)), Some(crate::StreamError::NotFound));
	assert_eq!(miss("mic.hang/a", None), Some(crate::StreamError::NotFound));

	let claim = producer.claim("cam.hang/jobs", RouteOptions::default()).unwrap();
	let asked = consumer.lookup(Path::from_static("cam.hang/jobs/a"), None).into_inner();
	assert!(asked.poll_ok(&kio::Waiter::noop()).is_pending());
	assert_eq!(queued(&claim).await.path().as_str(), "cam.hang/jobs/a");
}

/// A local follower beneath a broadcast waits for its own path to appear there.
#[kio::test]
#[cfg(feature = "async")]
async fn a_follower_beneath_a_broadcast_waits_for_its_path() {
	let producer = origin(1).produce();
	let source = producer.route("cam.hang", RouteOptions::default()).unwrap();
	source.announce().unwrap();
	let mut following = producer.consume().follow("cam.hang/transcode.hang", None).unwrap();
	let early = kio::clock::timeout(Duration::from_secs(1), following.available()).await;
	assert!(early.is_err(), "nothing serves the path yet");
	let nested = producer
		.route("cam.hang/transcode.hang", RouteOptions::default())
		.unwrap();
	nested.announce().unwrap();
	let found = following
		.available()
		.await
		.unwrap()
		.expect("follows the nested broadcast");
	assert_eq!(found.info().identity, Some(nested.identity()));
}

/// An excluded producer can neither publish into the excluded subtree nor serve
/// a request there through a covering prefix route.
#[kio::test]
#[cfg(feature = "async")]
async fn excluded_subtree_is_never_published_or_served() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let excluded = producer.exclude(".stats").unwrap();
	assert!(excluded.route(".stats/node", RouteOptions::default()).is_err());
	assert!(excluded.claim(".stats", RouteOptions::default()).is_err());

	let server = excluded.claim("", RouteOptions::default()).unwrap();
	let Err(err) = consumer.request(".stats/evil", None).await else {
		panic!("excluded path served")
	};
	assert!(
		matches!(err, Error::Stream(crate::StreamError::Unroutable)),
		"got {err:?}"
	);

	let pending = consumer.request("room/alice", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "room/alice");
	request.serve(broadcast::Info::new().produce());
	pending.await.expect("resolves outside the excluded subtree");
}

/// A producer excluding hidden paths beneath a prefix publishes and serves its plain
/// paths there, but neither publishes nor serves a hidden one, even through a claim
/// covering it, while paths outside the prefix stay its own.
#[kio::test]
#[cfg(feature = "async")]
async fn hidden_paths_are_never_published_or_served_beneath_an_excluded_prefix() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let limited = producer.exclude_hidden("robot/d").unwrap();
	assert!(limited.route("robot/d/cam/.server", RouteOptions::default()).is_err());
	assert!(limited.route("robot/d/.cam", RouteOptions::default()).is_err());
	assert!(limited.claim("robot/d/cam/.client", RouteOptions::default()).is_err());
	let _plain = limited.route("robot/d/cam", RouteOptions::default()).unwrap();
	let _outside = limited.route("robot/.server/d", RouteOptions::default()).unwrap();

	let server = limited.claim("robot/d", RouteOptions::default()).unwrap();
	let Err(err) = consumer.request("robot/d/feed/.server", None).await else {
		panic!("a hidden path served through a covering claim")
	};
	assert!(
		matches!(err, Error::Stream(crate::StreamError::Unroutable)),
		"got {err:?}"
	);

	let pending = consumer.request("robot/d/feed", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "robot/d/feed");
	request.serve(broadcast::Info::new().produce());
	pending.await.expect("resolves a plain path beneath the prefix");
}

#[kio::test]
#[cfg(feature = "async")]
async fn served_requests_coalesce() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer.forward("room", RouteInfo::new()).unwrap();

	let first = consumer.request("room/alice", None);
	let second = consumer.request("room/alice", None);

	let request = queued(&server).await;
	// Only one request reaches the server.
	assert!(server.poll_requested(&kio::Waiter::noop()).is_pending());

	let source = broadcast::Info::new().produce();
	request.serve(&source);

	let first = first.await.expect("resolves");
	let second = second.await.expect("resolves");
	assert!(first.is_clone(&second));
}

#[kio::test]
#[cfg(feature = "async")]
async fn retract_rejects_pending_requests() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer.forward("room", RouteInfo::new()).unwrap();

	let pending = consumer.request("room/alice", None);
	drop(server);

	let err = pending.await.err().unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));

	// With the route gone, later requests are unroutable immediately.
	let err = consumer
		.request("room/alice", None)
		.now_or_never()
		.expect("unroutable")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));
}

#[kio::test]
#[cfg(feature = "async")]
async fn follow_survives_serving_route_retraction() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	// Three identical routes, oldest first: the newest identical route wins
	// requests, and swapping between them emits no announce update.
	let standby_server = producer.forward("room", RouteInfo::new()).unwrap();
	let second_server = producer.forward("room", RouteInfo::new()).unwrap();
	let incumbent_server = producer.forward("room", RouteInfo::new()).unwrap();

	let mut following = consumer.follow("room/alice", None).unwrap();
	let mut resolving = Box::pin(following.available());
	assert!((&mut resolving).now_or_never().is_none());

	// Each incumbent dies with the front's request in flight on it: the
	// front's watcher observes the retraction and retries through the next
	// standby instead of parking on an announce update that never comes. Two
	// retractions in a row, so the announce stream's initial coverage replay
	// cannot paper over the missing retry.
	drop(incumbent_server);
	assert!((&mut resolving).now_or_never().is_none());
	drop(second_server);
	assert!((&mut resolving).now_or_never().is_none());

	let request = queued(&standby_server).await;
	let source = broadcast::Info::new().produce();
	request.serve(&source);

	let resolved = resolving.await.expect("resolves via the standby").unwrap();
	assert_eq!(resolved.info().path.as_str(), "room/alice");
}

#[kio::test]
async fn split_horizon_skips_routes_through_the_requester() {
	let producer = origin(1).produce();
	let _server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[7])))
		.unwrap();

	// The requester's own bytes must not be served back to it.
	let excluded = producer.consume().excluding(origin(7));
	let err = excluded
		.request("room/alice", None)
		.now_or_never()
		.expect("unroutable")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));

	// A clean requester resolves through the route (the request queues).
	let clean = producer.consume().excluding(origin(8));
	let pending = clean.request("room/alice", None);
	assert!(pending.now_or_never().is_none());
}

/// A route reports the session it entered through: none for one that entered here, a
/// client session's included, and for one a peer or upstream handle landed, the id the
/// session was assigned rather than the hop it arrived from, none when no session landed it.
#[kio::test]
async fn routes_report_where_they_entered() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let upstream = producer.clone().with_link(Link::Upstream);
	let mut announced = producer.consume().routes();

	let _ingest = producer
		.forward(
			"client",
			RouteInfo::new()
				.with_hops(hops(&[5]))
				.with_via(origin(5))
				.with_peer_node(node(6)),
		)
		.unwrap();
	let _gateway = producer.route("gateway", RouteOptions::default()).unwrap();
	let _forwarded = peer
		.forward(
			"forwarded",
			RouteInfo::new()
				.with_hops(hops(&[5, 7]))
				.with_via(origin(7))
				.with_peer_node(node(9)),
		)
		.unwrap();
	let _upstream = upstream
		.forward(
			"upstream",
			RouteInfo::new()
				.with_hops(hops(&[8]))
				.with_via(origin(8))
				.with_peer_node(node(8)),
		)
		.unwrap();
	let _unnamed = peer.route("unnamed", RouteOptions::default()).unwrap();

	assert_eq!(announced.expect_next_active("client").await.peer_node(), None);
	assert_eq!(announced.expect_next_active("gateway").await.peer_node(), None);
	assert_eq!(
		announced.expect_next_active("forwarded").await.peer_node(),
		crate::NodeId::new(9)
	);
	assert_eq!(
		announced.expect_next_active("upstream").await.peer_node(),
		crate::NodeId::new(8)
	);
	assert_eq!(announced.expect_next_active("unnamed").await.peer_node(), None);

	// The mark survives narrowing the handle.
	let scoped = peer.scope("room", &Prefixes::all()).unwrap();
	let _nested = scoped.forward("x", RouteInfo::new().with_peer_node(node(8))).unwrap();
	assert_eq!(
		announced.expect_next_active("room/x").await.peer_node(),
		crate::NodeId::new(8)
	);
}

/// A caller that only polls with `try_next` still gets a held update once its
/// hold passes. Nothing else wakes the idle driver, so the hold's own timer
/// must, or the origin's clock never reaches the deadline.
#[kio::test]
#[cfg(feature = "async")]
async fn try_next_delivers_a_held_update() {
	// Let paused time pass and every task woken by it run.
	#[cfg(feature = "async")]
	async fn step(by: Duration) {
		kio::clock::sim::advance(by).await;
		for _ in 0..10 {
			kio::clock::sim::yield_now().await;
		}
	}

	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let mut announced = producer.consume().routes();
	step(Duration::from_millis(1)).await;

	// One identity, so the winner moving between routes is an update, not a restart.
	let route = |chain: &[u64], via| {
		RouteInfo::new()
			.with_identity(identity(), 0)
			.with_hops(hops(chain))
			.with_via(origin(via))
	};
	let near = peer.forward("room", route(&[9, 2], 2)).unwrap();
	Routes::active(announced.try_next().expect("no next"), &Path::new("room").unwrap());

	let _far = peer.forward("room", route(&[9, 3, 4], 4)).unwrap();
	drop(near);
	assert!(announced.try_next().is_none(), "the update is held");
	step(Duration::from_millis(1)).await;
	assert!(announced.try_next().is_none(), "the update is still held");
	step(DEFAULT_UPDATE_HOLD).await;
	match announced.try_next().expect("the hold passed") {
		RouteEvent {
			kind: RouteKind::Update,
			announce: update,
		} => assert_eq!(update.route.hops, hops(&[9, 3, 4])),
		other => panic!("should be an update: got {other:?}"),
	}
}

/// Two peers carry the same `k` broadcasts of one publisher, and both go away a
/// broadcast at a time, the cursor polled after each change. The first peer's
/// withdrawals queue `k` held updates; the second's, in the opposite order, make
/// each ready behind the held rest. A poll touches only what is due, so the wave
/// costs each cursor O(k log k) steps, not O(k²).
#[test]
fn a_withdrawal_wave_costs_k_log_k_steps() {
	for k in [64usize, 256, 1024] {
		let (producer, mut driver) = Producer::new(Config::from(origin(1)));
		driver
			.poll(
				Instant::ZERO.saturating_add(Duration::from_secs(1)),
				&kio::Waiter::noop(),
			)
			.unwrap();
		let peer = producer.clone().with_link(Link::Peer);
		// One identity, so the winner moving between routes is an update, not a restart.
		let route = |chain: &[u64], via| {
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(chain))
				.with_via(origin(via))
		};
		let mut near = Vec::new();
		let mut far = Vec::new();
		for i in 0..k {
			near.push(peer.forward(format!("room/{i}"), route(&[9, 2], 2)).unwrap());
			far.push(peer.forward(format!("room/{i}"), route(&[9, 3, 4], 4)).unwrap());
		}
		let mut announced = producer.consume().routes();
		for _ in 0..k {
			assert!(matches!(
				announced.try_next(),
				Some(RouteEvent {
					kind: RouteKind::Start,
					..
				})
			));
		}
		let before = announced.state.read().steps;

		for route in near {
			drop(route);
			assert!(announced.try_next().is_none(), "the update is held");
		}
		for (i, route) in far.into_iter().enumerate().rev() {
			drop(route);
			match announced.try_next() {
				Some(RouteEvent {
					kind: RouteKind::Offline,
					announce: end,
				}) => assert_eq!(end.prefix, Path::new(&format!("room/{i}")).unwrap()),
				other => panic!("should go offline: got {other:?}"),
			}
		}

		let steps = announced.state.read().steps - before;
		let bound = 4 * k * (k.ilog2() as usize + 1);
		assert!(steps <= bound, "{k} broadcasts took {steps} steps, over {bound}");
	}
}

/// A new route and a removal are delivered at once. A change of the best route
/// within one identity waits out the update hold, and a newer change during the
/// wait replaces it. So does a switch between hop-chain routes to one publisher that
/// each session minted its own identity for, since the wire carries none: it is
/// delivered as a restart, once. One onto another publisher goes at once.
#[kio::test]
#[cfg(feature = "async")]
async fn a_changed_route_waits_out_the_hold() {
	for minted in [false, true] {
		let producer = origin(1).produce();
		let peer = producer.clone().with_link(Link::Peer);
		let mut announced = producer.consume().routes();
		// Holds count on the driver's clock, which starts at its first poll.
		kio::clock::sleep(Duration::from_millis(1)).await;

		let named = identity();
		let route = |chain: &[u64], via| {
			let identity = match minted {
				true => crate::identity::minted(),
				false => named.clone(),
			};
			RouteInfo::new()
				.with_identity(identity, 0)
				.with_hops(hops(chain))
				.with_via(origin(via))
		};
		let near = peer.forward("room", route(&[9, 2], 2)).unwrap();
		announced.expect_next_active("room").await;

		// The best route changes twice; the consumer sees only the last, once.
		let far = peer.forward("room", route(&[9, 3, 4], 4)).unwrap();
		let farther = peer.forward("room", route(&[9, 5, 6, 7], 7)).unwrap();
		let start = kio::clock::now();
		drop(near);
		drop(far);
		let kind = match minted {
			true => RouteKind::Restart,
			false => RouteKind::Update,
		};
		let event = announced.next().await.unwrap();
		assert_eq!(event.kind, kind, "minted {minted}: {event:?}");
		assert_eq!(event.announce.route.hops, hops(&[9, 5, 6, 7]));
		assert_eq!(kio::clock::now() - start, DEFAULT_UPDATE_HOLD, "minted {minted}");
		announced.assert_next_wait();

		// The last route goes: retracted at once.
		drop(farther);
		announced.expect_next_offline("room").await;
	}

	// Another publisher's broadcast at the path restarts it at once.
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let mut announced = producer.consume().routes();
	kio::clock::sleep(Duration::from_millis(1)).await;
	let route = |chain: &[u64], via| {
		RouteInfo::new()
			.with_identity(crate::identity::minted(), 0)
			.with_hops(hops(chain))
			.with_via(origin(via))
	};
	let old = peer.forward("room", route(&[9, 2], 2)).unwrap();
	announced.expect_next_active("room").await;
	let _new = peer.forward("room", route(&[8, 3, 4], 4)).unwrap();
	let start = kio::clock::now();
	drop(old);
	let event = announced.next().await.unwrap();
	assert_eq!(event.kind, RouteKind::Restart, "{event:?}");
	assert_eq!(event.announce.route.hops, hops(&[8, 3, 4]));
	assert_eq!(kio::clock::now(), start);
}

/// After a retraction, a worse path to the same publisher waits out the
/// quarantine, under its identity or, for a hop chain, any identity a session
/// minted. An anonymous route names no publisher, so one after it is not held.
#[kio::test]
#[cfg(feature = "async")]
async fn a_retraction_quarantines_a_named_publisher() {
	for minted in [false, true] {
		let producer = origin(1).produce();
		let peer = producer.clone().with_link(Link::Peer);
		let mut announced = producer.consume().routes();
		kio::clock::sleep(Duration::from_millis(1)).await;

		// Every path is to one publisher, so to one identity, unless each session
		// minted its own.
		let named = identity();
		let route = |chain: &[u64], via| {
			let identity = match minted {
				true => crate::identity::minted(),
				false => named.clone(),
			};
			RouteInfo::new()
				.with_identity(identity, 0)
				.with_hops(hops(chain))
				.with_via(origin(via))
		};

		let near = peer.forward("named", route(&[9, 2], 2)).unwrap();
		announced.expect_next_active("named").await;
		drop(near);
		announced.expect_next_offline("named").await;
		let start = kio::clock::now();
		let _stale = peer.forward("named", route(&[9, 3, 4], 4)).unwrap();
		match announced.next().await.unwrap() {
			RouteEvent {
				kind: RouteKind::Start,
				announce,
			} => assert_eq!(announce.route.hops, hops(&[9, 3, 4])),
			other => panic!("should be a start: got {other:?}"),
		}
		assert!(kio::clock::now() - start >= RETRACT_QUARANTINE, "minted {minted}");
		if minted {
			continue;
		}

		let near = peer.forward("anonymous", route(&[0, 2], 2)).unwrap();
		announced.expect_next_active("anonymous").await;
		drop(near);
		announced.expect_next_offline("anonymous").await;
		let _other = peer.forward("anonymous", route(&[0, 3, 4], 4)).unwrap();
		announced.expect_next_active("anonymous").await;

		// Retract and announce cycles at one clock reading queue the prefix once,
		// whether or not the route names its publisher.
		let queued = announced.anchoring.len();
		for chain in [[9, 2], [0, 2], [9, 2], [0, 2]] {
			let churn = peer.forward("churn", route(&chain, 2)).unwrap();
			announced.expect_next_active("churn").await;
			drop(churn);
			announced.expect_next_offline("churn").await;
		}
		assert_eq!(announced.anchoring.len(), queued + 1);

		// A quarantine is forgotten once it ends: the cursor wakes to anchor it,
		// then again to drop it.
		let gone = peer.forward("gone", route(&[9, 2], 2)).unwrap();
		announced.expect_next_active("gone").await;
		drop(gone);
		announced.expect_next_offline("gone").await;
		assert!(!announced.retracted.is_empty());
		for _ in 0..2 {
			announced.assert_next_wait();
			kio::clock::sleep(RETRACT_QUARANTINE).await;
		}
		announced.assert_next_wait();
		assert!(announced.retracted.is_empty(), "the ended quarantine is still held");
	}
}

/// A peer withdrawing a prefix hides the routes there through it, so the next
/// best is never a path derived from the one withdrawn. Announcing again
/// revives them, and nothing is remembered once no route passes through it.
#[kio::test]
async fn withdrawn_peer_hides_routes_through_it() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let mut announced = producer.consume().routes();

	// Publisher 9 ingests at relay 2; relay 3 relays 2's route.
	let direct = || RouteInfo::new().with_hops(hops(&[9, 2])).with_via(origin(2));
	let first = peer.forward("room", direct()).unwrap();
	let relayed = peer
		.forward("room", RouteInfo::new().with_hops(hops(&[9, 2, 3])).with_via(origin(3)))
		.unwrap();
	announced.expect_next_active("room").await;
	announced.assert_next_wait();

	// Relay 2 withdraws: the relayed copy goes with it rather than taking over.
	first.withdrawn();
	announced.expect_next_ended("room").await;
	announced.assert_next_wait();

	// Relay 2 announces again, and the relayed copy is live with it.
	let second = peer.forward("room", direct()).unwrap();
	announced.expect_next_active("room").await;
	assert!(producer.shared.lock().withdrawn.is_empty());

	// Nothing passes through relay 2 once both routes are gone.
	second.withdrawn();
	drop(relayed);
	announced.expect_next_ended("room").await;
	assert!(producer.shared.lock().withdrawn.is_empty());
}

/// The route layer letting go of one copy of a lite-07 claim takes every copy of the
/// same identity and showing with it, a copy still at an older epoch, or one another
/// node announced again across a scoped grant, too: a cursor sees the claim end or go
/// offline, never a move onto another copy first. A later showing's copy stays.
#[kio::test]
async fn retiring_a_claim_retires_every_copy() {
	for ended in [true, false] {
		let producer = origin(1).produce();
		let peer = producer.clone().with_link(Link::Peer);
		let mut announced = producer.consume().routes();
		let copy = |node: u64, cost: u64| {
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[node]))
				.with_cost(cost)
				.with_node(Some(node_id(node)))
		};
		let near = peer.forward("room", copy(7, 1)).unwrap();
		let _far = peer.forward("room", copy(7, 2)).unwrap();
		announced.expect_next_active("room").await;
		announced.assert_next_wait();
		near.retire(ended);
		match ended {
			true => announced.expect_next_ended("room").await,
			false => announced.expect_next_offline("room").await,
		}
		announced.assert_next_wait();

		// A session that has yet to take the newer epoch still holds the older one.
		let newer = |node: u64, cost: u64| copy(node, cost).with_identity(identity(), 1);
		let near = peer.forward("room", newer(7, 1)).unwrap();
		let _stale = peer.forward("room", copy(7, 2)).unwrap();
		announced.expect_next_active("room").await;
		announced.assert_next_wait();
		near.retire(ended);
		match ended {
			true => announced.expect_next_ended("room").await,
			false => announced.expect_next_offline("room").await,
		}
		announced.assert_next_wait();

		// Two domains' adopters claim it, one showing: the route layer lets both go.
		let near = peer.forward("room", copy(7, 1)).unwrap();
		let _adopted = peer.forward("room", copy(8, 3)).unwrap();
		announced.expect_next_active("room").await;
		announced.assert_next_wait();
		near.retire(ended);
		match ended {
			true => announced.expect_next_ended("room").await,
			false => announced.expect_next_offline("room").await,
		}
		announced.assert_next_wait();

		// Another node's claim in a later showing stays.
		let later = Lane {
			lifecycle: 1,
			..Lane::default()
		};
		let near = peer.forward("room", copy(7, 1)).unwrap();
		let _other = peer.forward("room", copy(8, 3).with_lane(later)).unwrap();
		announced.expect_next_active("room").await;
		announced.assert_next_wait();
		near.retire(ended);
		let other = announced.expect_next_active("room").await;
		assert_eq!(other.node, Some(node_id(8)), "ended: {ended}");
	}
}

/// A route that moves and moves back before its cursor is read says nothing: the update
/// it queued would repeat what the consumer already holds. A move that stays is delivered.
#[kio::test]
async fn a_move_back_before_delivery_says_nothing() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let mut announced = producer.consume().routes();
	let route = |cost: u64| {
		RouteInfo::new()
			.with_identity(identity(), 0)
			.with_hops(hops(&[9]))
			.with_cost(cost)
			.with_node(Some(node_id(9)))
	};
	let _far = peer.forward("room", route(2)).unwrap();
	announced.expect_next_active("room").await;
	announced.assert_next_wait();

	let near = peer.forward("room", route(1)).unwrap();
	drop(near);
	announced.assert_next_wait();

	let _near = peer.forward("room", route(1)).unwrap();
	let moved = announced.expect_next_active("room").await;
	assert_eq!(moved.cost, Cost::from(1));
	announced.assert_next_wait();
}

/// A copy whose session releases it only after the route layer showed the claim again
/// through another session retires its own showing, not the new one, even when the new
/// one's chain passes through the old one's last hop, whichever claimant the new one is.
#[kio::test]
async fn a_late_retirement_spares_a_later_showing() {
	for (ended, claimant) in [(true, 7), (false, 7), (true, 8), (false, 8)] {
		let producer = origin(1).produce();
		let peer = producer.clone().with_link(Link::Peer);
		let mut announced = producer.consume().routes();
		let copy = |chain: &[u64], node: u64, cost: u64, lifecycle: u64| {
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(chain))
				.with_cost(cost)
				.with_node(Some(node_id(node)))
				.with_lane(Lane {
					lifecycle,
					..Lane::default()
				})
		};
		let old = peer.forward("room", copy(&[7], 7, 1, 1)).unwrap();
		announced.expect_next_active("room").await;
		announced.assert_next_wait();
		let _new = peer.forward("room", copy(&[7, 9], claimant, 2, 2)).unwrap();
		old.retire(ended);
		let new = announced.expect_next_active("room").await;
		assert_eq!(new.cost, Cost::from(2), "ended: {ended}, claimant {claimant}");
		announced.assert_next_wait();
	}
}

/// Overlapping sessions carrying one identity are independent claims, regardless of
/// announcement order, and falling back from one to the other is the same stream.
#[kio::test]
async fn old_session_withdrawal_keeps_newer_route() {
	for old_first in [false, true] {
		let producer = origin(1).produce();
		let peer = producer.clone().with_link(Link::Peer);
		let mut announced = producer.consume().routes();
		let route = RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[9, 2]));
		let first = peer.forward("room", route.clone()).unwrap();
		let second = peer.forward("room", route.clone()).unwrap();
		announced.expect_next_active("room").await;
		announced.assert_next_wait();
		let remaining = if old_first {
			first.withdrawn();
			second
		} else {
			second.withdrawn();
			first
		};
		announced.assert_next_wait();
		assert!(producer.shared.lock().withdrawn.is_empty());
		remaining.withdrawn();
		announced.expect_next_ended("room").await;
		assert!(producer.shared.lock().withdrawn.is_empty());
	}
}

#[kio::test]
async fn withdrawn_route_no_longer_covers_requests() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let direct = peer.forward("room", RouteInfo::new().with_hops(hops(&[9, 2]))).unwrap();
	let _relayed = peer
		.forward("room", RouteInfo::new().with_hops(hops(&[9, 2, 3])))
		.unwrap();
	let path = Path::from_static("room/video");
	let id = producer
		.shared
		.read()
		.routes
		.covering(&path)
		.find(|entry| entry.hops.iter().last() == Some(&origin(3)))
		.unwrap()
		.id;
	assert!(producer.shared.read().routes.covers(&path, id));
	direct.withdrawn();
	assert!(!producer.shared.read().routes.covers(&path, id));
}

/// A change of source alone is delivered: the same chain and cost arriving
/// from a peer instead of a client is a different fact for the consumer. Under one
/// identity it is an update.
#[kio::test]
#[cfg(feature = "async")]
async fn source_change_is_an_update() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let mut announced = producer.consume().routes();

	let route = RouteInfo::new()
		.with_identity(identity(), 0)
		.with_hops(hops(&[7]))
		.with_via(origin(7))
		.with_peer_node(node(7));
	let _forwarded = peer.forward("room", route.clone()).unwrap();
	assert_eq!(
		announced.expect_next_active("room").await.peer_node(),
		crate::NodeId::new(7)
	);

	// The newest identical route wins, so the local twin takes over.
	let local = producer.forward("room", route).unwrap();
	match announced.next().await.expect("no next") {
		RouteEvent {
			kind: RouteKind::Update,
			announce,
		} => assert_eq!(announce.route.peer_node(), None),
		other => panic!("should be an update: got {other:?}"),
	}

	drop(local);
	assert_eq!(
		announced.expect_next_active("room").await.peer_node(),
		crate::NodeId::new(7)
	);
}

#[kio::test]
async fn local_view_hides_peer_routes() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let mut local = producer.consume().local().routes();

	let _forwarded = peer
		.forward("remote", RouteInfo::new().with_hops(hops(&[7])).with_via(origin(7)))
		.unwrap();
	local.assert_next_wait();

	// A path both ingested here and forwarded by a peer shows the local route,
	// and retracts from the local view when the local route goes, even though
	// the peer's still covers it.
	let _shadow = peer
		.forward("both", RouteInfo::new().with_hops(hops(&[7])).with_via(origin(7)))
		.unwrap();
	let ingest = producer
		.forward(
			"both",
			RouteInfo::new().with_hops(hops(&[5])).with_via(origin(5)).with_cost(9),
		)
		.unwrap();
	assert_eq!(local.expect_next_active("both").await.peer_node(), None);
	drop(ingest);
	local.expect_next_offline("both").await;

	// Resolution agrees with the cursor: a peer-only path is unroutable here,
	// while the full view queues the request on the peer's route.
	let err = producer
		.consume()
		.local()
		.request("remote/alice", None)
		.now_or_never()
		.expect("unroutable")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));
	assert!(
		producer
			.consume()
			.request("remote/alice", None)
			.now_or_never()
			.is_none()
	);
}

/// An upstream link is offered what entered here and what other peers
/// forwarded, but never a route learned on another upstream link, and the
/// best route it sees skips a better upstream one.
#[kio::test]
async fn upstream_view_hides_upstream_routes() {
	let producer = origin(1).produce();
	let peer = producer.clone().with_link(Link::Peer);
	let core = producer.clone().with_link(Link::Upstream);
	let mut toward_core = core.consume().routes();
	let mut everyone = producer.consume().routes();

	let _core = core
		.forward("core", RouteInfo::new().with_hops(hops(&[7])).with_peer_node(node(7)))
		.unwrap();
	assert_eq!(
		everyone.expect_next_active("core").await.peer_node(),
		crate::NodeId::new(7)
	);
	toward_core.assert_next_wait();

	let _mesh = peer
		.forward("mesh", RouteInfo::new().with_hops(hops(&[8])).with_peer_node(node(8)))
		.unwrap();
	assert_eq!(
		toward_core.expect_next_active("mesh").await.peer_node(),
		crate::NodeId::new(8)
	);

	// A path both an upstream and a mesh peer reach: the upstream route is
	// cheaper, yet the upstream view selects the mesh peer's.
	let _cheap = core
		.forward("both", RouteInfo::new().with_hops(hops(&[7])).with_via(origin(7)))
		.unwrap();
	let mesh = peer
		.forward(
			"both",
			RouteInfo::new()
				.with_hops(hops(&[8]))
				.with_peer_node(node(8))
				.with_cost(9),
		)
		.unwrap();
	assert_eq!(
		toward_core.expect_next_active("both").await.peer_node(),
		crate::NodeId::new(8)
	);
	drop(mesh);
	toward_core.expect_next_offline("both").await;

	// Resolution agrees with the cursor: an upstream-only path is unroutable
	// toward an upstream, while the full view queues it on the core's route.
	let err = core
		.consume()
		.request("core/alice", None)
		.now_or_never()
		.expect("unroutable")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));
	assert!(producer.consume().request("core/alice", None).now_or_never().is_none());
}

/// A handler that rejects a path with `Unroutable` while its route stands
/// gives the requester that answer; the front must not re-ask the same route
/// forever, which would spin the origin driver.
#[kio::test]
#[cfg(feature = "async")]
async fn handler_rejection_is_final() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer.forward("room", RouteInfo::new()).unwrap();

	let pending = consumer.request("room/alice", None);
	let request = queued(&server).await;
	request.reject(Error::Stream(crate::StreamError::Unroutable));
	let err = kio::clock::timeout(Duration::from_secs(5), pending)
		.await
		.expect("the front must give up, not spin")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));

	// The route still stands and serves the next path.
	let pending = consumer.request("room/bob", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "room/bob");
	let served = broadcast::Info::new().produce();
	request.serve(&served);
	pending.await.expect("resolves");
}

#[kio::test]
#[cfg(feature = "async")]
async fn claim_answer_is_hidden_until_published() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let mut pending = Box::pin(consumer.request("room/alice", None));
	assert!((&mut pending).now_or_never().is_none());

	let prepared = queued(&claim).await.route(RouteOptions::hidden()).unwrap();
	let _track = prepared
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	assert!((&mut pending).now_or_never().is_none());

	prepared.announce().unwrap();
	let resolved = pending.await.unwrap();
	assert_eq!(resolved.info().identity, prepared.route().unwrap().identity);
	assert_ne!(
		resolved.info().identity,
		claim.route().unwrap().identity,
		"the job is a stream of its own"
	);
	assert!(resolved.track("video").is_ok());
}

/// A hidden job's route is listed by no cursor until it announces, under its identity.
#[kio::test]
#[cfg(feature = "async")]
async fn a_hidden_job_route_is_listed_only_once_announced() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	announced.assert_next_active("room");
	let pending = producer.consume().request("room/alice", None);
	let prepared = queued(&claim).await.route(RouteOptions::hidden()).unwrap();
	assert!(prepared.route().is_none());
	announced.assert_next_wait();

	prepared.announce().unwrap();
	let identity = prepared.route().and_then(|route| route.identity);
	assert_eq!(identity, Some(prepared.identity()), "the job's own identity");
	match announced.expect_next().await {
		RouteEvent {
			kind: RouteKind::Start,
			announce,
		} => {
			assert_eq!(announce.prefix.as_str(), "room/alice");
			assert_eq!(announce.route.identity, identity);
		}
		other => panic!("should start beneath the claim: got {other:?}"),
	}
	assert_eq!(pending.await.unwrap().info().identity, identity);
}

/// Route clones share announcement control, while a fill handle on its broadcast
/// keeps the broadcast alive but not the route.
#[kio::test]
#[cfg(feature = "async")]
async fn route_clones_share_control_and_fill_handles_do_not_retain_it() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut events = consumer.routes();
	let publication = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let fill = publication.broadcast().clone();
	let control = publication.clone();
	publication.announce().unwrap();
	assert_eq!(events.expect_next_active("room/alice").await.identity, Some(identity()));
	control.withdraw();
	events.expect_next_ended("room/alice").await;
	assert!(publication.route().is_none());
	publication.announce().unwrap();
	assert_eq!(events.expect_next_active("room/alice").await.identity, Some(identity()));
	drop(control);
	events.assert_next_wait();
	let held = consumer.request("room/alice", None).await.unwrap();
	drop(publication);
	events.expect_next_ended("room/alice").await;
	assert!(matches!(
		consumer.request("room/alice", None).await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(!held.is_closed(), "the fill handle keeps the broadcast alive");
	drop(fill);
}

/// A withdrawn stale publication cannot remove a replacement identity's route.
#[kio::test]
#[cfg(feature = "async")]
async fn stale_publication_control_cannot_withdraw_a_replacement() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let old = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let replacement_identity: crate::Identity = "01900000-0000-7000-8000-000000000002".parse().unwrap();
	let replacement = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(replacement_identity.clone(), 0),
		)
		.unwrap();
	old.withdraw();
	old.broadcast().close();
	assert_eq!(
		replacement.route().unwrap().identity,
		Some(replacement_identity.clone())
	);
	let resolved = consumer
		.request("room/alice", replacement_identity.clone())
		.await
		.unwrap();
	assert_eq!(resolved.info().identity.as_ref(), Some(&replacement_identity));
}

/// A refused answer keeps its announcer withheld, so a clone cannot announce it later.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refused_prepared_answer_cannot_announce_later() {
	let producer = origin(1).produce();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let _pending = producer.consume().request("room/alice", None);
	let prepared = queued(&claim).await.route(RouteOptions::hidden()).unwrap();
	let clone = prepared.clone();

	drop(claim);
	assert!(matches!(
		prepared.announce(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(matches!(clone.announce(), Err(Error::Closed)));
}

#[kio::test]
#[cfg(feature = "async")]
async fn dropping_a_prepared_claim_answer_refuses_the_request() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let pending = consumer.request("room/alice", None);
	let prepared = queued(&claim).await.route(RouteOptions::hidden()).unwrap();
	drop(prepared);
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// Whether a held request reports nobody waits on it, without waiting.
#[cfg(feature = "async")]
fn unwanted(request: &Request) -> bool {
	request.poll_unwanted(&kio::Waiter::noop()).is_ready()
}

/// A held request is unwanted once its only requester leaves, and stays so: a new
/// requester gets a new request rather than reviving the skipped one.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_is_unwanted_once_its_requester_leaves() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let pending = consumer.request("room/alice", None);
	let request = queued(&claim).await;
	assert!(!unwanted(&request));

	drop(pending);
	settle(|| unwanted(&request)).await;

	let pending = consumer.request("room/alice", None);
	let fresh = queued(&claim).await;
	assert!(unwanted(&request), "a new requester never revives it");
	assert!(!unwanted(&fresh));
	drop(request);
	fresh.serve(broadcast::Info::new().produce());
	pending.await.expect("the fresh request answers");
}

/// Coalesced requesters share one request: it is unwanted only once the last leaves.
#[kio::test]
#[cfg(feature = "async")]
async fn a_coalesced_request_is_unwanted_once_the_last_requester_leaves() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let first = consumer.request("room/alice", None);
	let second = consumer.request("room/alice", None);
	let request = queued(&claim).await;

	drop(first);
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert!(!unwanted(&request), "the second requester still waits");
	assert!(
		claim.poll_requested(&kio::Waiter::noop()).is_pending(),
		"one request for both"
	);

	drop(second);
	settle(|| unwanted(&request)).await;
}

/// A front moving to a cheaper route leaves the request it held unwanted, while its
/// requester resolves through the new route.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_is_unwanted_once_its_front_moves_to_another_route() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let pool = producer.claim("room", RouteOptions::default().with_cost(5)).unwrap();
	let pending = consumer.request("room/alice", None);
	let request = queued(&pool).await;

	let node = producer.claim("room", RouteOptions::default().with_cost(1)).unwrap();
	let moved = queued(&node).await;
	settle(|| unwanted(&request)).await;
	assert!(!unwanted(&moved));

	let served = broadcast::Info::new().produce();
	moved.serve(&served);
	pending.await.expect("resolves through the cheaper route");
}

/// A front moving to a route that serves at once, such as a local broadcast, also
/// leaves the request it held unwanted.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_is_unwanted_once_a_direct_route_takes_over() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let pool = producer.claim("room", RouteOptions::default().with_cost(5)).unwrap();
	let pending = consumer.request("room/alice", None);
	let request = queued(&pool).await;

	let _direct = producer
		.route("room/alice", RouteOptions::default().with_cost(1))
		.unwrap();
	settle(|| unwanted(&request)).await;
	pending.await.expect("resolves through the direct route");
}

/// A front that gives up a switch without asking anew, because its serving route is
/// the best again, leaves the switch's request unwanted.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_is_unwanted_once_its_front_gives_up_the_switch() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let options = |cost: u64| RouteOptions::default().with_identity(identity(), 0).with_cost(cost);
	let serving = producer.claim("room", options(5)).unwrap();
	let pending = consumer.request("room/alice", None);
	let source = broadcast::Info::new().produce();
	queued(&serving).await.serve(&source);
	let _resolved = pending.await.expect("resolves through the serving claim");

	let cheaper = producer.claim("room", options(1)).unwrap();
	let switch = queued(&cheaper).await;
	assert!(!unwanted(&switch));

	cheaper.set_cost(10).unwrap();
	settle(|| unwanted(&switch)).await;
}

/// Withdrawing a prefix route releases its pending requests, so a hidden job route
/// prepared for one is refused rather than announced, and the requester is refused.
#[kio::test]
#[cfg(feature = "async")]
async fn a_job_route_for_a_withdrawn_prefix_is_never_announced() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	announced.assert_next_active("room");
	let pending = producer.consume().request("room/alice", None);
	let job = queued(&claim).await.route(RouteOptions::hidden()).unwrap();

	claim.withdraw();
	announced.expect_next_ended("room").await;
	assert!(matches!(
		job.announce(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(!job.is_announced());
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	announced.assert_next_wait();

	// The prefix route itself comes back and answers new requests.
	claim.announce().unwrap();
	announced.assert_next_active("room");
	let _again = producer.consume().request("room/bob", None);
	assert_eq!(queued(&claim).await.path().as_str(), "room/bob");
}

/// An answer prepared before the claim changed identity is refused, never announced.
#[kio::test]
#[cfg(feature = "async")]
async fn a_prepared_answer_for_a_released_request_is_never_announced() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	announced.assert_next_active("room");
	let _pending = producer.consume().request("room/alice", None);
	let prepared = queued(&claim).await.route(RouteOptions::hidden()).unwrap();

	claim
		.update(RouteInfo::new().with_identity(crate::Identity::random(), 0))
		.unwrap();
	announced.expect_next_restarted("room").await;
	assert!(matches!(
		prepared.announce(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	announced.assert_next_wait();
}

/// A published job must stop answering through its claim when its exact route leaves,
/// even while its fill handle and readers keep the broadcast alive.
#[kio::test]
#[cfg(feature = "async")]
async fn a_withdrawn_publication_is_not_a_cached_claim_answer() {
	let producer = origin(1).produce();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let path = Path::from_static("room/alice");
	let pending = producer.consume().request(path.clone(), None);
	let publication = queued(&claim).await.route(RouteOptions::default()).unwrap();
	let held = pending.await.unwrap();
	publication.withdraw();
	assert!(
		claim.server().lock().served.get(&path).is_none(),
		"withdrawn job still cached"
	);
	let next = producer.consume().request(path, None);
	let request = queued(&claim).await;
	request.reject(Error::Stream(crate::StreamError::App(42)));
	assert!(next.await.is_err());
	drop(held);
}

/// A job's route carries its own identity, and its end leaves the claim's as it is: the
/// claim announces nothing new, and its sibling jobs and later answers are untouched.
#[kio::test]
#[cfg(feature = "async")]
async fn a_jobs_end_leaves_the_claims_identity() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	announced.assert_next_active("room");
	let routing = claim.identity();

	let answer = async |path: &str| {
		let pending = consumer.request(path, None);
		let published = queued(&claim).await.route(RouteOptions::default()).unwrap();
		let resolved = pending.await.unwrap();
		assert_eq!(
			resolved.info().identity,
			Some(published.identity()),
			"{path}: resolved the job"
		);
		published
	};

	let alice = answer("room/alice").await;
	assert_ne!(alice.identity(), routing, "the job took the claim's identity");
	announced.assert_next_active("room/alice");
	let bob = answer("room/bob").await;
	assert_ne!(bob.identity(), alice.identity(), "sibling jobs share a stream");
	announced.assert_next_active("room/bob");

	alice.withdraw();
	announced.expect_next_ended("room/alice").await;
	drop(alice);
	announced.assert_next_wait();
	assert_eq!(claim.identity(), routing, "a job's end moved the claim");

	// The restarted job is a new stream; the sibling keeps its own.
	let restarted = answer("room/alice").await;
	assert_ne!(restarted.identity(), routing);
	drop(bob);
	assert_eq!(claim.identity(), routing);
	drop(restarted);
}

/// A request pinned to the claim's identity, such as a peer's on moq-lite 07 that resolved
/// the path through the claim, is answered for a sibling path whatever other jobs beneath the
/// claim have ended meanwhile: their ends never move the claim off the identity it pinned.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_pinned_to_the_claim_survives_a_sibling_jobs_end() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let routing = claim.identity();

	let reader = consumer.request("room/alice", None);
	let alice = queued(&claim).await.route(RouteOptions::default()).unwrap();
	reader.await.unwrap();

	let pinned = consumer.request("room/bob", routing.clone());
	let request = queued(&claim).await;
	alice.broadcast().close();
	drop(alice);
	let broadcast = broadcast::Info::default().produce();
	request.serve(broadcast.consume());
	let resolved = pinned.await.expect("the claim still serves its identity");
	assert_eq!(resolved.info().identity, Some(routing));
}

/// A job announcing releases the requesters waiting on its path through the claim rather
/// than answering them under the claim's identity: an unpinned one resolves the job's own
/// identity, while one pinned to the claim's is refused, and a later one pinned to it is
/// refused without asking the claim's handler for a second job.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_pinned_to_the_claim_is_refused_once_its_job_announces() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let routing = claim.identity();

	// Even on a wire without identities, a peer starts on the claim. Check both
	// creating the front and joining it while the answer is still pending.
	let first = consumer.lookup(Path::from_static("room/alice"), None);
	let joined = consumer.lookup(Path::from_static("room/alice"), None);
	let pinned = consumer.request("room/alice", routing.clone());
	let unpinned = consumer.request("room/alice", None);
	let job = queued(&claim).await.route(RouteOptions::hidden()).unwrap();
	let identity = job.identity();
	job.announce().unwrap();
	assert_eq!(job.identity(), identity, "announcing changed the job's identity");
	for peer in [first, joined] {
		assert!(matches!(peer.await, Err(Error::Stream(crate::StreamError::Unroutable))));
	}
	assert!(matches!(
		pinned.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert_eq!(unpinned.await.unwrap().info().identity, Some(identity));

	let again = consumer.request("room/alice", routing).await;
	assert!(matches!(again, Err(Error::Stream(crate::StreamError::Unroutable))));
	assert!(
		claim.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the claim's handler was asked for a second job"
	);
}

/// A claim's held answer belongs to the claim's identity, but once this origin publishes the
/// path under another identity, the claim refuses a request pinned to it rather than hand
/// that answer out again, as it refuses before ever answering.
#[kio::test]
#[cfg(feature = "async")]
async fn a_claims_held_answer_is_refused_once_this_origin_publishes_its_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let routing = claim.identity();

	let first = consumer.request("room/alice", None);
	let held = broadcast::Info::default().produce();
	queued(&claim).await.serve(held.consume());
	let first = first.await.unwrap();
	assert_eq!(first.info().identity, Some(routing.clone()));

	let _route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let pinned = consumer.request("room/alice", routing).await;
	assert!(matches!(pinned, Err(Error::Stream(crate::StreamError::Unroutable))));
}

/// The same for a fresh pin to a broader claim that a narrower one outranks, while an
/// earlier pin still holds the broader claim's answer.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fresh_pin_to_a_broader_claim_is_refused_once_this_origin_publishes_its_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let broad = producer.claim("room", RouteOptions::default()).unwrap();
	let _narrow = producer.claim("room/alice", RouteOptions::default()).unwrap();
	let routing = broad.identity();

	let first = consumer.request("room/alice", routing.clone());
	let held = broadcast::Info::default().produce();
	queued(&broad).await.serve(held.consume());
	let first = first.await.unwrap();
	assert_eq!(first.info().identity, Some(routing.clone()));

	let _route = producer.route("room/alice", RouteOptions::default()).unwrap();
	let pinned = consumer.request("room/alice", routing).await;
	assert!(matches!(pinned, Err(Error::Stream(crate::StreamError::Unroutable))));
}

/// A pin to an application claim is refused only while a broadcast this origin publishes
/// wins the path origin-wide, as the claim's handler judges it: a local view that hides a
/// cheaper peer route still asks the claim, which answers.
#[kio::test]
#[cfg(feature = "async")]
async fn a_local_pin_to_a_claim_is_asked_while_a_peer_route_wins_origin_wide() {
	let producer = origin(1).produce();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let routing = claim.identity();
	let _published = producer
		.route("room/alice", RouteOptions::default().with_cost(5))
		.unwrap();
	let _peer = producer
		.clone()
		.with_link(Link::Peer)
		.forward(
			"room/alice",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[7]))
				.with_via(origin(7)),
		)
		.unwrap();

	let pinned = producer.consume().local().request("room/alice", routing.clone());
	let held = broadcast::Info::default().produce();
	queued(&claim).await.serve(held.consume());
	let resolved = pinned.await.expect("the claim answers its pin");
	assert_eq!(resolved.info().identity, Some(routing));
}

/// A pin to an application claim refused because this origin publishes the path is the
/// claim's verdict: a pinned follower gets it at once rather than wait for the routes to move.
#[kio::test]
#[cfg(feature = "async")]
async fn a_pinned_follower_is_refused_at_once_while_this_origin_publishes_its_path() {
	let producer = origin(1).produce();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let _published = producer.route("room/alice", RouteOptions::default()).unwrap();

	let mut following = producer.consume().follow("room/alice", claim.identity()).unwrap();
	let first = kio::clock::timeout(Duration::from_secs(1), following.available())
		.await
		.expect("the refusal waited for a route change");
	assert!(
		matches!(first, Err(Error::Stream(crate::StreamError::Unroutable))),
		"got {:?}",
		first.err()
	);
}

/// A job at its claim's own path ranks in the claim's tier, where cost comes first, so it
/// may never cost more than the claim: a pricier one would lose its path to the claim,
/// which would ask its handler for another. Creating one is refused, along with its
/// requesters, and so is re-pricing either past the other. A job beneath a broader claim
/// is more specific and costs what it likes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_job_never_costs_more_than_its_claim_at_the_claims_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer
		.claim("room/alice", RouteOptions::default().with_cost(5))
		.unwrap();

	let pending = consumer.request("room/alice", None);
	let refused = queued(&claim).await.route(RouteOptions::default().with_cost(6));
	assert!(
		matches!(refused, Err(Error::Stream(crate::StreamError::Unroutable))),
		"a pricier job was created"
	);
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	let pending = consumer.request("room/alice", None);
	let refused = queued(&claim).await.route(RouteOptions::hidden().with_cost(6));
	assert!(
		matches!(refused, Err(Error::Stream(crate::StreamError::Unroutable))),
		"a pricier hidden job was created"
	);
	assert!(matches!(
		pending.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	let pending = consumer.request("room/alice", None);
	let job = queued(&claim)
		.await
		.route(RouteOptions::default().with_cost(5))
		.unwrap();
	assert_eq!(pending.await.unwrap().info().identity, Some(job.identity()));
	assert!(matches!(
		job.set_cost(6),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert_eq!(job.route().unwrap().cost, Cost::from(5), "a refused re-price landed");
	assert!(matches!(
		claim.set_cost(4),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert_eq!(claim.route().unwrap().cost, Cost::from(5), "a refused re-price landed");

	// Hidden, the job keeps a price for its next announce, which checks it again.
	job.withdraw();
	claim.set_cost(4).unwrap();
	assert!(matches!(
		job.set_cost(6),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	job.set_cost(4).unwrap();
	job.announce().unwrap();
	// So does a hidden claim, and a job priced up meanwhile keeps it from announcing, though
	// a change that keeps its price stands.
	claim.withdraw();
	assert!(matches!(
		claim.set_cost(3),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	job.set_cost(6).unwrap();
	claim.set_auth(None).unwrap();
	assert!(matches!(
		claim.announce(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(claim.route().is_none(), "the claim announced below its job");
	claim.set_cost(6).unwrap();
	claim.announce().unwrap();

	// A handle's link priority never ranks a claim created here above its job.
	let carol = producer
		.clone()
		.with_priority(Priority::new(1))
		.claim("room/carol", RouteOptions::default())
		.unwrap();
	let pending = consumer.request("room/carol", None);
	let job = queued(&carol).await.route(RouteOptions::default()).unwrap();
	assert_eq!(pending.await.unwrap().info().identity, Some(job.identity()));
	drop(job);

	// Under a broader claim, the job is more specific and wins whatever it costs.
	let broad = producer.claim("room", RouteOptions::default()).unwrap();
	let pending = consumer.request("room/bob", None);
	let bob = queued(&broad)
		.await
		.route(RouteOptions::default().with_cost(9))
		.unwrap();
	assert_eq!(pending.await.unwrap().info().identity, Some(bob.identity()));
	bob.set_cost(10).unwrap();
}

/// Once a job ends, a request pinned to its identity is refused without asking the
/// claim, which serves another stream, while an unpinned one starts the next job.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_pinned_to_an_ended_job_is_refused() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();

	let pending = consumer.request("room/alice", None);
	let job = queued(&claim).await.route(RouteOptions::default()).unwrap();
	let held = pending.await.unwrap();
	let ended = job.identity();
	job.broadcast().close();
	drop(job);

	let pinned = consumer.request("room/alice", ended.clone()).await;
	assert!(matches!(pinned, Err(Error::Stream(crate::StreamError::Unroutable))));
	assert!(
		claim.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the claim was asked"
	);

	let pending = consumer.request("room/alice", None);
	let restarted = queued(&claim).await.route(RouteOptions::default()).unwrap();
	assert_ne!(restarted.identity(), ended);
	let fresh = pending.await.unwrap();
	assert!(!fresh.is_clone(&held), "joined the ended job");
}

/// A claim and its job end independently: a job outliving its claim keeps its stream,
/// and the claim's end touches nothing the job serves.
#[kio::test]
#[cfg(feature = "async")]
async fn a_claim_and_its_job_end_independently() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let pending = consumer.request("room/alice", None);
	let job = queued(&claim).await.route(RouteOptions::default()).unwrap();
	let held = pending.await.unwrap();
	let identity = job.identity();

	drop(claim);
	assert_eq!(job.identity(), identity);
	let again = consumer.request("room/alice", identity.clone()).await.unwrap();
	assert!(again.is_clone(&held), "the job's stream ended with its claim");
	drop(job);
	assert!(consumer.request("room/alice", identity).await.is_err());
}

/// Named identities stay as named: a claim's, whatever its jobs do, and a job's.
#[kio::test]
#[cfg(feature = "async")]
async fn named_identities_stay_named() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let stable = identity();
	let claim = producer
		.claim("room", RouteOptions::default().with_identity(stable.clone(), 0))
		.unwrap();

	let named = identity();
	let pending = consumer.request("room/alice", None);
	let job = queued(&claim)
		.await
		.route(RouteOptions::default().with_identity(named.clone(), 0))
		.unwrap();
	assert_eq!(pending.await.unwrap().info().identity, Some(named.clone()));
	assert_eq!(job.identity(), named);
	drop(job);
	assert_eq!(claim.identity(), stable);
}

/// A request pinned to an identity resolves only through the answer published under
/// it, never by asking the claim, which serves another identity.
#[kio::test]
#[cfg(feature = "async")]
async fn a_pinned_request_resolves_only_through_the_published_identity() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = producer.claim("room", RouteOptions::default()).unwrap();
	let unknown = consumer.request("room/alice", crate::Identity::random());
	assert!(matches!(
		unknown.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	let pending = consumer.request("room/alice", None);
	let published = queued(&claim).await.route(RouteOptions::default()).unwrap();
	let identity = published.route().unwrap().identity.unwrap();
	pending.await.expect("resolves");

	let pinned = consumer.request("room/alice", identity.clone()).await;
	assert_eq!(pinned.expect("resolves").info().identity.as_ref(), Some(&identity));
	let stale = consumer.request("room/alice", crate::Identity::random());
	assert!(matches!(
		stale.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// A refusal from the longest prefix is the answer: neither a costlier advertiser of
/// that prefix nor a catch-all is asked instead.
#[kio::test]
#[cfg(feature = "async")]
async fn refusal_never_falls_through() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let catch_all = producer.forward("", RouteInfo::new()).unwrap();
	let winner = producer.forward("room", RouteInfo::new()).unwrap();
	let sibling = producer.forward("room", RouteInfo::new().with_cost(2)).unwrap();

	let mut pending = Box::pin(consumer.request("room/alice", None));
	assert!((&mut pending).now_or_never().is_none());
	queued(&winner)
		.await
		.reject(Error::Stream(crate::StreamError::NotFound));
	let mut result = None;
	settle(|| {
		result = (&mut pending).now_or_never();
		result.is_some()
	})
	.await;
	let err = result.unwrap().err().unwrap();
	assert!(
		matches!(err, Error::Stream(crate::StreamError::NotFound)),
		"unexpected end: {err}"
	);

	for other in [&sibling, &catch_all] {
		assert!(other.poll_requested(&kio::Waiter::noop()).is_pending());
	}
}

/// A refusal from a route a local broadcast superseded while it was pending is moot:
/// the request resolves to the local broadcast instead of ending.
#[kio::test]
#[cfg(feature = "async")]
async fn superseded_refusal_does_not_end_the_request() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let stale = producer.forward("room", RouteInfo::new()).unwrap();

	let mut pending = Box::pin(consumer.request("room/alice", None));
	assert!((&mut pending).now_or_never().is_none());
	let request = queued(&stale).await;

	// The local broadcast wins before the front sees the rejection.
	let local = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	local.announce().unwrap();
	request.reject(Error::Stream(crate::StreamError::NotFound));

	let mut result = None;
	settle(|| {
		result = (&mut pending).now_or_never();
		result.is_some()
	})
	.await;
	assert!(result.unwrap().is_ok(), "the superseded refusal ended the request");
}

/// The same holds for a more specific remote route: the beaten route's refusal is
/// moot, and the new winner is asked instead.
#[kio::test]
#[cfg(feature = "async")]
async fn refusal_from_a_beaten_route_asks_the_new_winner() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let stale = producer.forward("room", RouteInfo::new()).unwrap();

	let mut pending = Box::pin(consumer.request("room/alice", None));
	assert!((&mut pending).now_or_never().is_none());
	let request = queued(&stale).await;

	let winner = producer.forward("room/alice", RouteInfo::new()).unwrap();
	request.reject(Error::Stream(crate::StreamError::NotFound));
	let source = broadcast::Info::new().produce();
	queued(&winner).await.serve(&source);

	let mut result = None;
	settle(|| {
		result = (&mut pending).now_or_never();
		result.is_some()
	})
	.await;
	assert!(result.unwrap().is_ok(), "the beaten route's refusal ended the request");
}

/// Teardown rejects the parked request with the origin's own terminal cause.
#[kio::test]
#[cfg(feature = "async")]
async fn follow_reports_teardown_as_closed() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let consumer = producer.consume();
	let _server = producer.forward("room", RouteInfo::new()).unwrap();

	// Park on the covering route, past the loop's closed check.
	let mut following = consumer.follow("room/alice", None).unwrap();
	let mut resolving = Box::pin(following.available());
	assert!((&mut resolving).now_or_never().is_none());

	drop(driver);

	let err = kio::clock::timeout(Duration::from_secs(5), resolving)
		.await
		.expect("teardown resolves the wait")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Closed), "unexpected end: {err}");
}

/// A datagram track a published broadcast creates reaches a reader through the origin:
/// the front looks it up on the source it serves from.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_serves_its_sources_datagram_tracks() {
	let producer = origin(1).produce();
	let publication = producer.route("room", RouteOptions::default()).unwrap();
	let mut datagrams = publication
		.broadcast()
		.create_datagrams("audio", crate::datagram::Info::default())
		.unwrap();

	let front = producer.consume().request("room", None).await.unwrap();
	let mut reader = front.datagrams("audio").unwrap();
	datagrams
		.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
		.unwrap();
	let datagram = reader.recv().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(datagram.timestamp.value(), 0);
	assert!(matches!(
		front.datagrams("video"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

/// A front's datagram reader follows each route that takes over, holding the front by itself as
/// a relay's does, and lets it retire once it leaves.
#[kio::test]
#[cfg(feature = "async")]
async fn a_datagram_reader_follows_route_replacements() {
	use crate::datagram::{Datagram, Info};

	let producer = origin(1).produce();
	let consumer = producer.consume();
	let claim = |hop: u64, cost: u64| {
		let route = RouteInfo::new()
			.with_identity(identity(), 0)
			.with_hops(hops(&[hop]))
			.with_cost(cost);
		producer.forward("room/alice", route).unwrap()
	};
	let first = claim(10, 9);
	let pending = consumer.request("room/alice", None);
	let mut source = broadcast::Info::new().produce();
	let mut track = source.create_datagrams("audio", Info::default()).unwrap();
	queued(&first).await.serve(&source);
	let front = pending.await.unwrap();
	let mut reader = front.datagrams("audio").unwrap();
	drop(front);

	let mut claims = vec![first];
	for cost in [7, 5, 3] {
		track
			.write(Datagram::new(crate::Timestamp::unscaled(cost), "old"))
			.unwrap();
		assert_eq!(reader.recv().await.unwrap().unwrap().timestamp.value(), cost);

		let next = claim(10 + cost, cost);
		let replacement = broadcast::Info::new().produce();
		let mut datagrams = replacement.create_datagrams("audio", Info::default()).unwrap();
		queued(&next).await.serve(&replacement);
		// The reader is never polled meanwhile.
		settle(|| datagrams.priority().is_some()).await;
		assert_eq!(track.priority(), None);
		datagrams
			.write(Datagram::new(crate::Timestamp::unscaled(100 + cost), "new"))
			.unwrap();
		assert_eq!(reader.recv().await.unwrap().unwrap().timestamp.value(), 100 + cost);
		(source, track) = (replacement, datagrams);
		claims.push(next);
	}

	assert!(source.is_held());
	drop(reader);
	settle(|| !source.is_held()).await;
	assert_eq!(track.priority(), None);
}

/// A broadcast that finished its datagram track and went offline ends the reader cleanly, once it
/// read what was left, while one whose route died waits for the next and ends with the path.
#[kio::test]
#[cfg(feature = "async")]
async fn a_datagram_reader_ends_with_its_path() {
	use crate::datagram::{Datagram, Info};

	let producer = origin(1).produce();
	let publication = producer.route("room", RouteOptions::default()).unwrap();
	let mut track = publication
		.broadcast()
		.create_datagrams("audio", Info::default())
		.unwrap();
	let front = producer.consume().request("room", None).await.unwrap();
	let mut reader = front.datagrams("audio").unwrap();
	track
		.write(Datagram::new(crate::Timestamp::unscaled(1), "last"))
		.unwrap();
	track.finish();
	drop(publication);
	settle(|| front.is_closed()).await;
	assert_eq!(reader.recv().await.unwrap().unwrap().timestamp.value(), 1);
	assert!(reader.recv().await.unwrap().is_none());
	assert!(matches!(
		front.datagrams("audio"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));

	let publication = producer.route("room", RouteOptions::default()).unwrap();
	let track = publication
		.broadcast()
		.create_datagrams("audio", Info::default())
		.unwrap();
	let front = producer.consume().request("room", None).await.unwrap();
	let mut reader = front.datagrams("audio").unwrap();
	drop((publication, track));
	assert!(matches!(
		reader.recv().await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// A track first subscribed after the front is already serving another still
/// replays what its source holds, like the first track did.
#[kio::test]
#[cfg(feature = "async")]
async fn late_track_on_a_served_front_replays() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer.forward("room", RouteInfo::new()).unwrap();

	let source = broadcast::Info::new().produce();
	for name in ["a", "b"] {
		let track = source.create_track(name, crate::track::Info::timed()).unwrap();
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), name.as_bytes()))
			.unwrap();
		group.finish().unwrap();
		// The producer stays alive: the track is open, like a live SI track.
		std::mem::forget(track);
	}

	let pending = consumer.request("room/alice", None);
	queued(&server).await.serve(&source);
	let resolved = pending.await.expect("resolves");

	let budget = track::Subscription::default().with_max(Duration::from_secs(3600));
	for name in ["a", "b"] {
		let mut subscription = resolved
			.track(name)
			.unwrap()
			.subscribe(budget.clone())
			.await
			.expect("subscribe");
		let mut group = kio::clock::timeout(Duration::from_secs(5), subscription.recv_group())
			.await
			.expect("the late track must replay, not park")
			.expect("recv group")
			.expect("track ended early");
		let frame = group.read_frame().await.expect("read frame").expect("frame");
		assert_eq!(&frame.payload[..], name.as_bytes());
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn most_specific_prefix_shadows() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let broad_server = producer.forward("", RouteInfo::new()).unwrap();
	// A narrow advertise-only claim: requests under it must NOT route to the
	// broad server; they fall through to the (absent) fallback handler.
	let _narrow = producer.announce(".dash", RouteInfo::new()).unwrap();

	let err = consumer
		.request(".dash/pid", None)
		.now_or_never()
		.expect("unroutable")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));

	// Everything else still routes to the broad server.
	let _pending = consumer.request("room/alice", None);
	let request = queued(&broad_server).await;
	assert_eq!(request.path().as_str(), "room/alice");
}

#[kio::test]
#[cfg(feature = "async")]
async fn root_dynamic_serves_any_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut announced = consumer.routes();
	let dynamic = producer.forward("", RouteInfo::new()).unwrap();
	// The root claim is advertised like any other prefix.
	announced.expect_next_active("").await;

	let pending = consumer.request("anything/at/all", None);
	let request = queued(&dynamic).await;
	assert_eq!(request.path().as_str(), "anything/at/all");

	let source = broadcast::Info::new().produce();
	request.serve(&source);
	let resolved = pending.await.expect("resolves");
	assert_eq!(resolved.info().path.as_str(), "anything/at/all");

	// Nothing serves an uncovered path once the handler is gone.
	drop(dynamic);
	announced.expect_next_offline("").await;
	let err = consumer
		.request("something/else", None)
		.now_or_never()
		.expect("unroutable")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)));
}

/// A path outside the consumer's scope never reaches a live dynamic handler.
///
/// `scope` is authoritative, so an out-of-scope path is unauthorized before
/// routing can send a request to the handler. A `Request` carries only a path,
/// so the handler cannot tell who asked.
#[kio::test]
#[cfg(feature = "async")]
async fn out_of_scope_request_never_reaches_the_dynamic_handler() {
	let producer = origin(1).produce();
	let dynamic = producer.forward("", RouteInfo::new()).unwrap();
	let scoped = producer.consume().scope("", &scopes(&["tenant-a"])).unwrap();

	// `tenant-a-other` shares a character prefix but not a segment, so this
	// also pins that the check is segment-aware rather than textual.
	for path in ["tenant-b/live", "tenant-a-other/live"] {
		let refused = scoped
			.request(path, None)
			.now_or_never()
			.expect("an out-of-scope request must be refused synchronously, not queued");
		assert!(matches!(refused, Err(Error::Stream(crate::StreamError::Unauthorized))));
		assert!(
			dynamic.requested().now_or_never().is_none(),
			"the dynamic handler was asked to create a broadcast the requester may not read"
		);
	}
}

/// The route a follower's first event starts on.
#[cfg(feature = "async")]
fn started(event: Option<RouteEvent>) -> RouteInfo {
	match event.expect("routed") {
		RouteEvent {
			kind: RouteKind::Start,
			announce,
		} => announce.route,
		other => panic!("should start: got {other:?}"),
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn routes_wait_for_coverage() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let mut routes = consumer.path_routes("room/alice").unwrap();
	let mut fut = routes.next().boxed();
	assert!((&mut fut).now_or_never().is_none());

	// A covering prefix resolves the wait.
	let _a = producer.forward("room", RouteInfo::new().with_cost(3)).unwrap();
	let route = started(fut.now_or_never().expect("covered"));
	assert_eq!(route.cost, Cost::new(3));

	// Already covered: resolves immediately.
	let mut routes = consumer.path_routes("room/alice/cam").unwrap();
	started(routes.next().now_or_never().expect("covered"));
}

#[kio::test]
#[cfg(feature = "async")]
async fn routes_ignore_deeper_routes() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	// A deeper route does not cover the shorter path.
	let _deep = producer.forward("room/alice/cam", RouteInfo::new()).unwrap();
	let mut routes = consumer.path_routes("room/alice").unwrap();
	let mut fut = routes.next().boxed();
	assert!((&mut fut).now_or_never().is_none());

	let _exact = producer.forward("room/alice", RouteInfo::new()).unwrap();
	started(fut.now_or_never().expect("covered"));
}

#[kio::test]
#[cfg(feature = "async")]
async fn routes_accept_a_max_depth_path() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let path = (0..Path::MAX_PARTS)
		.map(|i| format!("s{i}"))
		.collect::<Vec<_>>()
		.join("/");
	assert_eq!(Path::new(&path).unwrap().parts().count(), Path::MAX_PARTS);

	assert!(consumer.allowed().matches(&path));

	let mut routes = consumer.path_routes(&path).unwrap();
	let mut fut = routes.next().boxed();
	assert!((&mut fut).now_or_never().is_none());

	// A covering root still resolves: the lookup must not require `path/**`.
	let _a = producer.forward("", RouteInfo::new()).unwrap();
	started(fut.now_or_never().expect("covered"));
}

#[kio::test]
#[cfg(feature = "async")]
async fn teardown_ends_everything() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let consumer = producer.consume();
	let _announcement = producer.announce("room", RouteInfo::new()).unwrap();
	let mut announced = consumer.routes();
	announced.expect_next_active("room").await;

	let _server = producer.forward("served", RouteInfo::new()).unwrap();
	let pending = consumer.request("served/path", None);

	drop(driver);

	// The cursor observes the end (after draining pending updates).
	announced.expect_next_active("served").await;
	assert!(announced.next().now_or_never().expect("ended").is_none());

	// Pending requests reject; new work refuses.
	assert!(matches!(pending.now_or_never().expect("rejected"), Err(Error::Closed)));
	assert!(matches!(producer.announce("x", RouteInfo::new()), Err(Error::Closed)));
	assert!(matches!(
		producer.route("x", RouteOptions::hidden()),
		Err(Error::Closed)
	));
	let err = consumer
		.request("y", None)
		.now_or_never()
		.expect("closed")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Closed));

	// A cursor born after the teardown is born ended.
	let mut late = consumer.routes();
	assert!(late.next().now_or_never().expect("ended").is_none());
}

/// A teardown with a snapshot in flight still owes what the cursor has not read.
#[test]
#[cfg(feature = "async")]
fn teardown_owes_what_a_snapshot_held() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let snapshot = producer.snapshot("room");
	let mut announced = producer.consume().routes();
	let _alice = producer.announce("room/alice", RouteInfo::new()).unwrap();

	drop(driver);
	assert!(!announced.is_synced(), "the queue is still owed");
	announced.assert_next_active("room/alice");
	assert!(announced.is_synced());
	drop(snapshot);
}

#[test]
fn internal_route_requests_are_closed_on_teardown() {
	let (producer, mut driver) = Producer::new(Config::from(origin(1)));
	let server = producer.forward("room", RouteInfo::new()).unwrap();
	let _pending = producer.consume().request("room/alice", None);
	driver.poll(Instant::now(), &kio::Waiter::noop()).unwrap();
	let Poll::Ready(Some(request)) = server.poll_requested(&kio::Waiter::noop()) else {
		panic!("front requested its route");
	};
	drop(driver);
	let request = request.0;
	assert!(matches!(request.producer.read().resolved, Some(Err(Error::Closed))));
}

/// An inline native executor can re-enter both tables from the rejection's wake.
#[test]
fn refusing_route_requests_wakes_after_unlocking() {
	struct Reenter {
		table: kio::Shared<SendCell<OriginState>>,
		server: kio::Shared<ServeState>,
		woken: AtomicBool,
	}
	impl Wake for Reenter {
		fn wake(self: Arc<Self>) {
			let _table = self.table.lock();
			let _server = self.server.read();
			self.woken.store(true, Ordering::SeqCst);
		}
	}

	for teardown in [false, true] {
		let (producer, mut driver) = Producer::new(Config::from(origin(1)));
		let server = producer.forward("room", RouteInfo::new()).unwrap();
		let _pending = producer.consume().request("room/alice", None);
		driver.poll(Instant::ZERO, &kio::Waiter::noop()).unwrap();
		let channel = server
			.server()
			.read()
			.requests
			.get(&Path::from_static("room/alice"))
			.unwrap()
			.consume();
		// Park on both the request's channel and the server's queue.
		let reenter = || {
			Arc::new(Reenter {
				table: producer.shared.clone(),
				server: server.server().clone(),
				woken: AtomicBool::new(false),
			})
		};
		let (request, queue) = (reenter(), reenter());
		let waiter = kio::Waiter::new(std::task::Waker::from(request.clone()));
		assert!(channel.poll(&waiter, |_| Poll::<()>::Pending).is_pending());
		let waiter = kio::Waiter::new(std::task::Waker::from(queue.clone()));
		assert!(server.server().poll(&waiter, |_| Poll::Pending).is_pending());
		if teardown {
			drop(driver);
		} else {
			drop(server);
		}
		assert!(request.woken.load(Ordering::SeqCst));
		assert!(queue.woken.load(Ordering::SeqCst));
	}
}

/// One live subscription reading a track through a remote front, plus the
/// bookkeeping to kill and replace its serving route.
#[cfg(feature = "async")]
struct ResumeRig {
	producer: Producer,
	resolved: broadcast::Consumer,
	subscription: track::Subscriber,
	/// Keeps the incumbent's track producing; dropping it would abort the
	/// track out from under the front mid-test.
	incumbent_track: track::Producer,
}

#[cfg(feature = "async")]
impl ResumeRig {
	/// Announce a served route with `first` as its first hop, materialize
	/// "room/alice" through it with a one-group "before" track, and subscribe.
	#[cfg(feature = "async")]
	async fn new(first: &[u64]) -> (Self, Claim, broadcast::Producer) {
		let producer = origin(1).produce();
		let consumer = producer.consume();

		let server = producer
			.forward(
				"room",
				RouteInfo::new().with_identity(identity(), 0).with_hops(hops(first)),
			)
			.unwrap();

		let pending = consumer.request("room/alice", None);
		let request = queued(&server).await;
		let source = broadcast::Info::new().produce();
		let track = source.create_track("video", crate::track::Info::timed()).unwrap();
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
			.unwrap();
		group.finish().unwrap();
		request.serve(&source);

		let resolved = pending.await.expect("resolves");
		let mut subscription = resolved
			.track("video")
			.unwrap()
			.subscribe(None)
			.await
			.expect("subscribe");
		let mut group = subscription
			.recv_group()
			.await
			.expect("recv group")
			.expect("track ended early");
		let frame = group.read_frame().await.expect("read frame").expect("frame");
		assert_eq!(&frame.payload[..], b"before");

		(
			Self {
				producer,
				resolved,
				subscription,
				incumbent_track: track,
			},
			server,
			source,
		)
	}

	/// Stand up a second served route with `first` as its first hop and hand
	/// back its handle, ready to answer the front's re-request.
	fn standby(&self, first: &[u64]) -> Claim {
		self.producer
			.forward(
				"room",
				RouteInfo::new().with_identity(identity(), 0).with_hops(hops(first)),
			)
			.unwrap()
	}
}

/// Accept the front's re-request on `server` with a source carrying the same
/// content stream (the delivered group plus its successor) and prove the
/// rig's subscription resumes onto it: the successor group is delivered on
/// the same subscription, at the group boundary.
#[cfg(feature = "async")]
async fn assert_resumes(rig: &mut ResumeRig, server: &Claim) {
	let request = queued(server).await;
	let replacement = broadcast::Info::new().produce();
	let track = replacement.create_track("video", crate::track::Info::timed()).unwrap();
	// The same content: group 0 was already delivered through the old route,
	// so the track resumes at group 1.
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	request.serve(&replacement);

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"resumed".as_ref()))
		.unwrap();
	group.finish().unwrap();

	let mut group = rig
		.subscription
		.recv_group()
		.await
		.expect("subscription survives the failover")
		.expect("track ended early");
	let frame = group.read_frame().await.expect("read frame").expect("frame");
	assert_eq!(&frame.payload[..], b"resumed");
}

/// Only an identity's highest epoch is eligible: a costlier route at a higher epoch
/// takes the front over from the cheaper older one still standing, and the reader
/// continues across the epoch change without a seam, since the identity's keys
/// continue. A new request joins the same broadcast.
#[kio::test]
#[cfg(feature = "async")]
async fn a_higher_epoch_supersedes_a_cheaper_route_and_the_reader_continues() {
	let (mut rig, _incumbent, _source) = ResumeRig::new(&[10]).await;
	let newer = rig
		.producer
		.forward(
			"room",
			RouteInfo::new()
				.with_identity(identity(), 1)
				.with_hops(hops(&[11]))
				.with_cost(9),
		)
		.unwrap();
	assert_resumes(&mut rig, &newer).await;
	let joined = rig.producer.consume().request("room/alice", None).await.unwrap();
	assert!(
		joined.is_clone(&rig.resolved),
		"a newcomer joins the continued broadcast"
	);
}

/// A claim of `src`'s identity at `epoch`, through relay `node`, shown `above` levels
/// beneath its prefix.
#[cfg(feature = "async")]
fn epoch_claim(epoch: u64, node: u64, above: u8) -> RouteInfo {
	RouteInfo::new()
		.with_identity(identity(), epoch)
		.with_hops(hops(&[node]))
		.with_node(Some(node_id(node)))
		.with_lane(Lane {
			above,
			..Lane::default()
		})
}

/// A front held through an older epoch keeps serving its readers while it waits on the
/// newer one, but a fresh request never resolves through it: with the newer epoch
/// winning and turned unavailable before it answers, the request waits on that epoch
/// and fails with its refusal.
#[kio::test]
#[cfg(feature = "async")]
async fn a_superseded_epoch_never_answers_a_fresh_request() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	// A claim of `src` filed at `src/a`, shown a level beneath its prefix.
	let filed = producer.forward("src/a", epoch_claim(1, 10, 1)).unwrap();
	let pending = consumer.request("src/a/b", None);
	let source = broadcast::Info::new().produce();
	let track = source.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&filed).await.serve(&source);
	let held = pending.await.expect("resolves through epoch 1");
	let mut subscription = held.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&track, &mut subscription, b"before").await;

	let newer = producer.forward("src", epoch_claim(2, 11, 0)).unwrap();
	let switch = queued(&newer).await;
	newer.update(newer.route().unwrap().with_available(false)).unwrap();

	let mut fresh = Box::pin(consumer.request("src/a/b", None));
	deliver(&track, &mut subscription, b"held").await;
	assert!(
		(&mut fresh).now_or_never().is_none(),
		"a fresh request must not resolve through the superseded epoch"
	);

	// No route reaches the newer epoch, so its session refuses whatever it is asked.
	switch.reject(Error::Stream(crate::StreamError::Unroutable));
	let mut result = None;
	settle(|| {
		while let Poll::Ready(Some(request)) = newer.poll_requested(&kio::Waiter::noop()) {
			request.reject(Error::Stream(crate::StreamError::Unroutable));
		}
		result = (&mut fresh).now_or_never();
		result.is_some()
	})
	.await;
	assert!(matches!(
		result.unwrap(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// The closed source's claim still wins for a newcomer. Only the held front has
/// ruled it out and asked the older epoch to take over.
#[kio::test]
#[cfg(feature = "async")]
async fn a_front_between_epochs_never_admits_a_fresh_request() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let older = producer.forward("src", epoch_claim(1, 10, 0)).unwrap();
	let newer = producer.forward("src", epoch_claim(2, 11, 0)).unwrap();
	let pending = consumer.request("src/a", None);
	let source = broadcast::Info::new().produce();
	queued(&newer).await.serve(&source);
	let held = pending.await.unwrap();

	// Join before the source leaves, but collect its answer between sources.
	let joined = consumer.request("src/a", None);
	source.close();
	let fallback = queued(&older).await;
	assert_eq!(
		joined.await.unwrap().incarnation().unwrap(),
		held.incarnation().unwrap()
	);
	let mut fresh = Box::pin(consumer.request("src/a", None));
	assert!((&mut fresh).now_or_never().is_none(), "joined a detached front");
	let asked = queued(&newer).await;
	let replacement = broadcast::Info::new().produce();
	fallback.serve(&replacement);
	asked.reject(Error::Stream(crate::StreamError::Unroutable));
	assert!(matches!(
		fresh.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert!(!held.is_closed());
}

/// An older epoch's answer to a request in flight when the newer epoch won never
/// resolves it: the front asks the newer epoch, whose refusal is the request's answer.
#[kio::test]
#[cfg(feature = "async")]
async fn an_older_epochs_answer_never_resolves_a_request_the_newer_one_won() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let filed = producer.forward("src/a", epoch_claim(1, 10, 1)).unwrap();
	let mut fresh = Box::pin(consumer.request("src/a/b", None));
	let asked = queued(&filed).await;

	// The newer epoch wins before the front hears the older one's answer.
	let newer = producer.forward("src", epoch_claim(2, 11, 0)).unwrap();
	asked.serve(broadcast::Info::new().produce());
	let switch = queued(&newer).await;
	assert!(
		(&mut fresh).now_or_never().is_none(),
		"the older epoch's answer must not resolve the request"
	);

	switch.reject(Error::Stream(crate::StreamError::Unroutable));
	let mut result = None;
	settle(|| {
		result = (&mut fresh).now_or_never();
		result.is_some()
	})
	.await;
	assert!(matches!(
		result.unwrap(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// An older epoch's answer whose route left the table before the front heard it never
/// resolves the request either: the newer epoch that replaced it is asked instead.
#[kio::test]
#[cfg(feature = "async")]
async fn an_older_epochs_answer_never_resolves_once_its_route_left() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let filed = producer.forward("src/a", epoch_claim(1, 10, 1)).unwrap();
	let mut fresh = Box::pin(consumer.request("src/a/b", None));
	let asked = queued(&filed).await;

	// The newer epoch replaces the older one's route before the front hears its answer.
	let newer = producer.forward("src", epoch_claim(2, 11, 0)).unwrap();
	asked.serve(broadcast::Info::new().produce());
	drop(filed);
	let switch = queued(&newer).await;
	assert!(
		(&mut fresh).now_or_never().is_none(),
		"the older epoch's answer must not resolve the request"
	);

	switch.reject(Error::Stream(crate::StreamError::Unroutable));
	let mut result = None;
	settle(|| {
		result = (&mut fresh).now_or_never();
		result.is_some()
	})
	.await;
	assert!(matches!(
		result.unwrap(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// Nor when the newer epoch, superseding it, leaves another identity winning: the
/// request resolves on that identity, never on the older epoch's departed answer.
#[kio::test]
#[cfg(feature = "async")]
async fn an_older_epochs_departed_answer_never_resolves_once_another_identity_wins() {
	let producer = Config {
		update_hold: Duration::ZERO,
		..Config::from(origin(1))
	}
	.produce();
	let consumer = producer.consume();
	let filed = producer.forward("src", epoch_claim(1, 10, 0).with_cost(1)).unwrap();
	let other = RouteInfo::new()
		.with_identity(crate::Identity::random(), 0)
		.with_hops(hops(&[12]))
		.with_node(Some(node_id(12)))
		.with_cost(5);
	let other = producer.forward("src", other).unwrap();
	let mut fresh = Box::pin(consumer.request("src/b", None));
	let asked = queued(&filed).await;

	// The newer epoch supersedes the older one, which leaves, so the other identity wins.
	let newer = producer.forward("src", epoch_claim(2, 11, 0).with_cost(9)).unwrap();
	asked.serve(broadcast::Info::new().produce());
	drop(filed);
	let switch = queued(&other).await;
	assert!(
		(&mut fresh).now_or_never().is_none(),
		"the older epoch's answer must not resolve the request"
	);

	switch.reject(Error::Stream(crate::StreamError::Unroutable));
	let mut result = None;
	settle(|| {
		result = (&mut fresh).now_or_never();
		result.is_some()
	})
	.await;
	assert!(matches!(
		result.unwrap(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	drop(newer);
}

/// A pool host that is full withdraws its route: a path it won moves to another host's
/// identity, so its broadcast ends and `follow` yields the other host's. A path the
/// other host won stays where it is.
#[kio::test]
#[cfg(feature = "async")]
async fn a_full_pool_host_withdraws_its_paths() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let host = |name: &str, hop| {
		producer
			.forward(
				"pool",
				RouteInfo::new()
					.with_identity(name.parse().unwrap(), 0)
					.with_hops(hops(&[hop])),
			)
			.unwrap()
	};
	// Pinned in `spread_hash_matches_js`: `a` wins `pool/job-0`.
	let a = host("a", 10);
	let b = host("b", 11);

	let mut follow = consumer.follow("pool/job-0", None).unwrap();
	let (first, ()) = futures_util::future::join(follow.available(), async {
		queued(&a).await.serve(broadcast::Info::new().produce());
	})
	.await;
	let first = first.unwrap().unwrap();
	assert_eq!(first.info().identity, Some("a".parse().unwrap()));

	drop(a);
	let (second, ()) = futures_util::future::join(follow.available(), async {
		queued(&b).await.serve(broadcast::Info::new().produce());
	})
	.await;
	let second = second.unwrap().unwrap();
	assert_eq!(second.info().identity, Some("b".parse().unwrap()));
	assert!(!second.is_clone(&first));
}

/// Letting go of the broadcast `follow` handed out retires it, which is no change to
/// the path: the follower neither asks its host again nor hands the same identity out
/// again. Its identity withdrawing later still hands out the next one.
#[kio::test]
#[cfg(feature = "async")]
async fn a_follower_dropping_its_broadcast_waits_for_another_identity() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let host = |name: &str, hop| {
		producer
			.forward(
				"pool",
				RouteInfo::new()
					.with_identity(name.parse().unwrap(), 0)
					.with_hops(hops(&[hop])),
			)
			.unwrap()
	};
	// Pinned in `spread_hash_matches_js`: `a` wins `pool/job-0`.
	let a = host("a", 10);
	let b = host("b", 11);

	let mut follow = consumer.follow("pool/job-0", None).unwrap();
	let (first, ()) = futures_util::future::join(follow.available(), async {
		queued(&a).await.serve(broadcast::Info::new().produce());
	})
	.await;
	let first = first.unwrap().unwrap();
	let weak = first.weak();
	drop(first);
	settle(|| weak.consume().poll_closed(&kio::Waiter::noop()).is_ready()).await;

	for _ in 0..3 {
		kio::clock::sleep(Duration::from_secs(20)).await;
		assert!(
			follow.poll_available(&kio::Waiter::noop()).is_pending(),
			"the same identity handed out again"
		);
		kio::clock::sim::yield_now().await;
		assert!(
			a.poll_requested(&kio::Waiter::noop()).is_pending(),
			"the host asked again"
		);
	}

	drop(a);
	let (second, ()) = futures_util::future::join(follow.available(), async {
		queued(&b).await.serve(broadcast::Info::new().produce());
	})
	.await;
	assert_eq!(second.unwrap().unwrap().info().identity, Some("b".parse().unwrap()));
}

/// Write one single-frame group and read it back through `subscription`.
#[cfg(feature = "async")]
async fn deliver(track: &track::Producer, subscription: &mut track::Subscriber, payload: &'static [u8]) {
	let mut group = track.append_next().unwrap();
	group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
	group.finish().unwrap();
	let mut group = next_group(subscription).await.unwrap().expect("track ended early");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], payload);
}

/// Another identity is another stream: a better route under one does not move the
/// subscription, and when its own route goes it ends rather than resuming elsewhere.
#[kio::test]
#[cfg(feature = "async")]
async fn another_identity_never_resumes_the_subscription() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let first = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])).with_cost(5))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let source = broadcast::Info::new().produce();
	let track = source.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&first).await.serve(&source);
	let resolved = pending.await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&track, &mut subscription, b"first").await;

	let second = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[11])).with_cost(1))
		.unwrap();
	deliver(&track, &mut subscription, b"pinned").await;

	drop(first);
	drop(track);
	drop(source);
	assert!(
		next_group(&mut subscription).await.is_err(),
		"the track ends with its route"
	);
	settle(|| resolved.is_closed()).await;
	assert!(
		second.poll_requested(&kio::Waiter::noop()).is_pending(),
		"a route of another identity is never asked to resume"
	);
}

/// Another identity winning the path takes new requests, while the subscriptions on
/// the old one stay with it until its route goes.
#[kio::test]
#[cfg(feature = "async")]
async fn another_identity_leaves_the_broadcast_in_flight() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let old = producer
		.route(
			"room/alice",
			RouteOptions::default()
				.with_identity(crate::Identity::random(), 0)
				.with_cost(9),
		)
		.unwrap();
	let old_track = old
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&old_track, &mut subscription, b"old").await;

	let new = producer
		.route(
			"room/alice",
			RouteOptions::default()
				.with_identity(crate::Identity::random(), 0)
				.with_cost(1),
		)
		.unwrap();
	let new_track = new
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	deliver(&old_track, &mut subscription, b"sticky").await;

	let replaced = consumer.request("room/alice", None).await.expect("resolves");
	assert!(!replaced.is_clone(&resolved));
	let mut fresh = replaced.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&new_track, &mut fresh, b"new").await;
	deliver(&old_track, &mut subscription, b"still").await;

	// The old publisher goes, and its subscription with it.
	drop(old_track);
	drop(old);
	assert!(
		!matches!(next_group(&mut subscription).await, Ok(Some(_))),
		"the old subscription outlived its route"
	);
	deliver(&new_track, &mut fresh, b"after").await;
}

/// A request in the same tick as another identity's announcement is never handed
/// the old front: its watcher has not noticed the replacement yet, but the
/// request mints a front on the new identity instead of joining the replaced one.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_racing_a_new_identity_skips_the_old_front() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let first = crate::Identity::random();
	let old = producer
		.route("room/alice", RouteOptions::default().with_identity(first.clone(), 0))
		.unwrap();
	let _old_track = old
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	assert_eq!(
		resolved.info().identity.as_ref(),
		Some(&first),
		"an unpinned request names what it resolved"
	);

	let identity = crate::Identity::random();
	let new = producer
		.route("room/alice", RouteOptions::default().with_identity(identity.clone(), 0))
		.unwrap();
	let new_track = new
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let named = consumer.request("room/alice", identity.clone());
	let bare = consumer.request("room/alice", None);

	let named = named.await.expect("the new identity resolves");
	let bare = bare.await.expect("the new identity resolves");
	assert!(
		!named.is_clone(&resolved),
		"a request naming the new identity got the old one"
	);
	assert!(!bare.is_clone(&resolved), "a bare request joined the replaced front");
	assert!(named.is_clone(&bare), "both share the new front");
	assert_eq!(
		bare.info().identity.as_ref(),
		Some(&identity),
		"an unpinned request names the new identity"
	);
	let mut subscription = named.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&new_track, &mut subscription, b"new").await;
}

/// Another identity winning while the front's first request is in flight beats that
/// route: its late answer is not what requesters resolve to.
#[kio::test]
#[cfg(feature = "async")]
async fn an_answer_racing_a_new_identity_resolves_the_winner() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let old = producer
		.forward("room", RouteInfo::new().with_identity(crate::Identity::random(), 0))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let request = queued(&old).await;

	// The answer and the new identity land in the same tick.
	let new = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(crate::Identity::random(), 0),
		)
		.unwrap();
	let new_track = new
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let stale = broadcast::Info::new().produce();
	let _stale_track = stale.create_track("video", crate::track::Info::timed()).unwrap();
	request.serve(&stale);

	let resolved = pending.await.expect("resolves the winner");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&new_track, &mut subscription, b"new").await;
}

/// A request held when its route changes identity carries over: the handler is asked
/// again under the new identity rather than the requester failing. The old answer is
/// neither served under the new identity nor cached for the next request, and a request
/// pinned to the old identity is refused. `answer_first` lands the old answer just
/// before the change instead of after, before the front takes it.
#[cfg(feature = "async")]
async fn held_request_across_an_identity_change(answer_first: bool) {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let old = crate::Identity::random();
	let dynamic = producer
		.forward("room", RouteInfo::new().with_identity(old.clone(), 0))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let pinned = consumer.request("room/alice", old);
	let request = queued(&dynamic).await;

	let stale = broadcast::Info::new().produce();
	let _stale_track = stale.create_track("video", crate::track::Info::timed()).unwrap();
	let identity = crate::Identity::random();
	if answer_first {
		request.serve(&stale);
		dynamic
			.update(dynamic.route().unwrap().with_identity(identity.clone(), 0))
			.unwrap();
	} else {
		dynamic
			.update(dynamic.route().unwrap().with_identity(identity.clone(), 0))
			.unwrap();
		request.serve(&stale);
	}

	let request = queued(&dynamic).await;
	let fresh = broadcast::Info::new().produce();
	let fresh_track = fresh.create_track("video", crate::track::Info::timed()).unwrap();
	request.serve(&fresh);
	let resolved = pending.await.expect("the request carries over to the new identity");
	assert_eq!(resolved.info().identity.as_ref(), Some(&identity));
	assert!(
		matches!(pinned.await, Err(Error::Stream(crate::StreamError::Unroutable))),
		"a request pinned to the old identity resolved"
	);
	let cached = dynamic.server().lock().served.get(&Path::from_static("room/alice"));
	assert!(
		cached.is_some_and(|cached| cached.consume().is_clone(&fresh.consume())),
		"the old answer was cached"
	);
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&fresh_track, &mut subscription, b"new").await;
}

#[kio::test]
#[cfg(feature = "async")]
async fn an_identity_change_asks_a_held_request_again() {
	for answer_first in [false, true] {
		held_request_across_an_identity_change(answer_first).await;
	}
}

/// A refusal that lands just before an identity change, before the front takes it,
/// was the old identity's answer: the request is asked again, not ended.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refusal_before_an_identity_change_is_asked_again() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let dynamic = producer
		.forward("room", RouteInfo::new().with_identity(crate::Identity::random(), 0))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	queued(&dynamic)
		.await
		.reject(Error::Stream(crate::StreamError::NotFound));
	let identity = crate::Identity::random();
	dynamic
		.update(dynamic.route().unwrap().with_identity(identity.clone(), 0))
		.unwrap();

	let fresh = broadcast::Info::new().produce();
	let fresh_track = fresh.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&dynamic).await.serve(&fresh);
	let resolved = pending.await.expect("the request carries over");
	assert_eq!(resolved.info().identity.as_ref(), Some(&identity));
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&fresh_track, &mut subscription, b"new").await;
}

/// A release is not undone by the identity coming back before the front looks: a
/// request held across A to B to A is asked again, not refused.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_held_across_an_identity_round_trip_is_asked_again() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let old = crate::Identity::random();
	let dynamic = producer
		.forward("room", RouteInfo::new().with_identity(old.clone(), 0))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let request = queued(&dynamic).await;

	dynamic
		.update(dynamic.route().unwrap().with_identity(crate::Identity::random(), 0))
		.unwrap();
	dynamic
		.update(dynamic.route().unwrap().with_identity(old.clone(), 0))
		.unwrap();
	let stale = broadcast::Info::new().produce();
	let _stale_track = stale.create_track("video", crate::track::Info::timed()).unwrap();
	request.serve(&stale);

	let fresh = broadcast::Info::new().produce();
	let fresh_track = fresh.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&dynamic).await.serve(&fresh);
	let resolved = pending.await.expect("the request carries over");
	assert_eq!(resolved.info().identity.as_ref(), Some(&old));
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	deliver(&fresh_track, &mut subscription, b"new").await;
}

/// Announce cursors follow an identity's newest epoch over a cheaper older one, and
/// deliver the change as an update: the same stream, continued.
#[kio::test]
#[cfg(feature = "async")]
async fn the_newest_epoch_is_announced_in_place() {
	let producer = origin(1).produce();
	let mut announced = producer.consume().routes();
	let identity = crate::Identity::random();
	let _old = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity.clone(), 1).with_cost(1),
		)
		.unwrap();
	assert_eq!(announced.expect_next_active("room/alice").await.cost, Cost::new(1));

	let new = producer
		.route(
			"room/alice",
			RouteOptions::default().with_identity(identity.clone(), 2).with_cost(9),
		)
		.unwrap();
	let newest = announced.expect_next_active("room/alice").await;
	assert_eq!(
		(newest.identity, newest.epoch, newest.cost),
		(Some(identity.clone()), 2, Cost::new(9))
	);

	// The older one still stands, so it comes back once the newer one goes.
	drop(new);
	let back = announced.expect_next_active("room/alice").await;
	assert_eq!((back.identity, back.epoch), (Some(identity), 1));
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_resolution_matches_its_route_incarnation() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let mut routes = consumer.routes();
	let standalone = broadcast::Info::new().produce();
	assert_eq!(standalone.consume().incarnation(), None);
	let mut held = Vec::new();
	let mut tokens = std::collections::HashSet::new();
	for (name, epoch, cost, kind) in [
		("a", 1, 3, RouteKind::Start),
		("a", 2, 2, RouteKind::Update),
		("b", 2, 1, RouteKind::Restart),
	] {
		let options = RouteOptions::default()
			.with_identity(name.parse().unwrap(), epoch)
			.with_cost(cost);
		let route = producer.route("live", options).unwrap();
		let event = routes.expect_next().await;
		assert_eq!(event.kind, kind);
		let token = event.announce.route.incarnation();
		assert!(tokens.insert(token.clone()));
		let resolved = consumer.request("live", None).await.unwrap();
		assert_eq!(resolved.incarnation(), Some(token.clone()));
		held.push((route, resolved, token));
	}
	for (_, resolved, token) in held {
		assert_eq!(resolved.clone().incarnation(), Some(token));
	}
}

/// A peer naming one publisher identity is never handed another.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_for_another_identity_is_refused() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let _broadcast = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();

	let other: crate::Identity = "01900000-0000-7000-8000-000000000002".parse().unwrap();
	let refused = consumer.request("room/alice", other).await;
	assert!(matches!(refused, Err(Error::Stream(crate::StreamError::Unroutable))));
	let named = consumer
		.request("room/alice", identity())
		.await
		.expect("the named identity resolves");
	assert_eq!(named.info().identity.as_ref(), Some(&identity()));
}

/// The driver's completion contract: it resolves once every producer handle
/// drops, however many read handles remain.
#[kio::test]
#[cfg(feature = "async")]
async fn driver_resolves_with_live_consumers() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let consumer = producer.consume();
	let run = crate::clock::run(driver);
	drop(producer);
	kio::clock::timeout(Duration::from_secs(5), run)
		.await
		.expect("driver must finish once the producers are gone");
	drop(consumer);
}

/// A source claiming the same content cannot change immutable track metadata:
/// the successor is refused instead of the subscriber's samples being read on
/// a different grid, and the verdict outlives the aborted logical track.
#[kio::test]
#[cfg(feature = "async")]
async fn incompatible_successor_is_refused() {
	for replacement in [
		track::Info::default().with_timescale(crate::Timescale::MICRO),
		track::Info::timed().with_priority(7),
		track::Info::timed().with_max_age(Duration::from_secs(7)),
	] {
		let (mut rig, incumbent, source) = ResumeRig::new(&[10]).await;
		let standby_server = rig.standby(&[10, 20]);
		drop(incumbent);
		drop(source);

		// The front re-requests through the standby, but its copy of the track is
		// on another grid. The incumbent's copy serves until it runs out, then the
		// refusal stands.
		let request = queued(&standby_server).await;
		let successor = broadcast::Info::new().produce();
		let track = successor.create_track("video", replacement).unwrap();
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
			.unwrap();
		group.finish().unwrap();
		request.serve(&successor);
		rig.incumbent_track.clone().abort(Error::Dropped).unwrap();

		assert!(
			matches!(
				rig.subscription.recv_group().await,
				Err(Error::Stream(crate::StreamError::NotSupported))
			),
			"the subscription must abort rather than resume onto incompatible metadata"
		);

		// Reopening the aborted logical track must not forget the broadcast's metadata.
		let reopened = rig.resolved.track("video").unwrap();
		assert!(matches!(
			reopened.info().await,
			Err(Error::Stream(crate::StreamError::NotSupported))
		));
		assert!(matches!(
			reopened.subscribe(None).await,
			Err(Error::Stream(crate::StreamError::NotSupported))
		));
	}
}

/// Write group `start` of `track`, holding `payload` alone.
#[cfg(feature = "async")]
fn write_group(track: &track::Producer, start: u64, payload: &'static [u8]) {
	let mut group = track.create_empty(crate::group::Info { start }).unwrap();
	group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
	group.finish().unwrap();
}

/// Read the next group of `subscription` within `patience`, as its start and only frame.
#[cfg(feature = "async")]
async fn read_group(subscription: &mut track::Subscriber, patience: Duration) -> Result<(u64, Vec<u8>), Error> {
	let mut group = kio::clock::timeout(patience, subscription.recv_group())
		.await
		.expect("the reader hangs")?
		.expect("track ended early");
	let frame = group.read_frame().await?.expect("frame");
	Ok((group.start, frame.payload.to_vec()))
}

/// Announce a route of the shared identity at `cost` that serves every request from `source`,
/// until the returned task is dropped.
#[cfg(feature = "async")]
fn serve_route(producer: &Producer, cost: u64, source: &broadcast::Producer) -> impl Sized + use<> {
	let claim = producer
		.forward("room", RouteInfo::new().with_identity(identity(), 0).with_cost(cost))
		.unwrap();
	let source = source.clone();
	kio::clock::sim::spawn(async move {
		while let Some(request) = claim.requested().await {
			request.serve(&source);
		}
	})
}

/// A track that a standby moved off its stalled route and that a better route then takes over,
/// answering the first request for it with `refuse`.
#[cfg(feature = "async")]
struct Beaten<R> {
	producer: Producer,
	subscription: track::Subscriber,
	/// The copy of the route the standby moved the track to.
	alternate: track::Producer,
	/// What the better route is asked.
	better: crate::broadcast::Requests,
	_held: (broadcast::Consumer, track::Producer, Vec<broadcast::Producer>, Vec<R>),
}

#[cfg(feature = "async")]
async fn beaten(refuse: crate::StreamError) -> Beaten<impl Sized> {
	let producer = Config {
		update_hold: Duration::ZERO,
		standby: true,
		..Config::from(origin(1))
	}
	.produce();
	let (stalled, moved) = (broadcast::Info::new().produce(), broadcast::Info::new().produce());
	let first = stalled.create_track("video", track::Info::timed()).unwrap();
	let alternate = moved.create_track("video", track::Info::timed()).unwrap();
	let mut routes = vec![serve_route(&producer, 5, &stalled), serve_route(&producer, 9, &moved)];
	let resolved = producer.consume().request("room/alice", None).await.unwrap();
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	for track in [&first, &alternate] {
		write_group(track, 0, b"zero");
	}
	let patience = Duration::from_secs(5);
	assert_eq!(read_group(&mut subscription, patience).await.unwrap().0, 0);
	// The serving route stalls, and its standby moves the track.
	kio::clock::sleep(Duration::from_millis(100)).await;
	write_group(&alternate, 1, b"one");
	assert_eq!(read_group(&mut subscription, patience).await.unwrap().0, 1);

	let newcomer = broadcast::Info::new().produce();
	let mut better = newcomer.requests();
	routes.push(serve_route(&producer, 1, &newcomer));
	kio::clock::timeout(patience, better.requested_track())
		.await
		.expect("the better route is asked")
		.unwrap()
		.reject(Error::Stream(refuse));
	kio::clock::sleep(Duration::from_millis(100)).await;
	// The copy it moved to keeps feeding it.
	write_group(&alternate, 2, b"two");
	assert_eq!(read_group(&mut subscription, patience).await.unwrap().0, 2);
	Beaten {
		producer,
		subscription,
		alternate,
		better,
		_held: (resolved, first, vec![stalled, moved, newcomer], routes),
	}
}

/// A better route refuses the track, and the alternate it stays on then fails and refuses it too:
/// the reader ends with the refusal rather than wait forever.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refused_takeover_ends_the_reader_once_its_alternate_fails() {
	let mut rig = beaten(crate::StreamError::NotSupported).await;
	rig.alternate.abort(Error::Dropped).unwrap();
	let ended = read_group(&mut rig.subscription, Duration::from_secs(20)).await;
	assert!(
		matches!(ended, Err(Error::Stream(crate::StreamError::NotSupported))),
		"{ended:?}"
	);
}

/// A better route loses the track once, then serves it when the table moves: when it stalls, its
/// standby still moves the track.
#[kio::test]
#[cfg(feature = "async")]
async fn a_takeover_serving_on_retry_still_yields_to_a_standby() {
	let mut rig = beaten(crate::StreamError::Unroutable).await;
	// A costlier route coming moves the table, with the better one still winning.
	let _other = serve_route(&rig.producer, 50, &broadcast::Info::new().produce());
	let better = kio::clock::timeout(Duration::from_secs(1), rig.better.requested_track())
		.await
		.expect("the better route is asked again")
		.unwrap()
		.accept(track::Info::timed());
	write_group(&better, 3, b"better");
	let patience = Duration::from_secs(30);
	assert_eq!(
		read_group(&mut rig.subscription, patience).await.unwrap(),
		(3, b"better".to_vec())
	);
	// It stalls while the alternate delivers.
	kio::clock::sleep(Duration::from_millis(100)).await;
	write_group(&rig.alternate, 3, b"better");
	write_group(&rig.alternate, 4, b"four");
	assert_eq!(read_group(&mut rig.subscription, patience).await.unwrap().0, 4);
}

/// Routes with one identity serve one broadcast: when the serving route dies, the
/// subscription resumes through another with that identity, whatever its first hop,
/// or with none at all.
#[kio::test]
#[cfg(feature = "async")]
async fn any_route_at_the_path_resumes_the_subscription() {
	let cases = [
		(&[10][..], &[10, 20][..]),
		(&[10][..], &[11][..]),
		(&[][..], &[][..]),
		(&[0][..], &[12][..]),
	];
	for (first, other) in cases {
		let (mut rig, incumbent, source) = ResumeRig::new(first).await;
		let standby = rig.standby(other);

		drop(incumbent);
		drop(source);
		rig.incumbent_track.clone().abort(Error::Dropped).unwrap();

		assert_resumes(&mut rig, &standby).await;
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_replacement_query_carries_the_readers_resume_floor() {
	let (mut rig, incumbent, source) = ResumeRig::new(&[10]).await;
	let mut group = rig
		.incumbent_track
		.create_empty(crate::group::Info { start: 5 })
		.unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"five".as_ref()))
		.unwrap();
	group.finish().unwrap();
	assert_eq!(rig.subscription.recv_group().await.unwrap().unwrap().start, 5);
	let standby = rig.standby(&[10, 20]);
	drop(incumbent);
	drop(source);
	rig.incumbent_track.clone().abort(Error::Dropped).unwrap();
	let replacement = broadcast::Info::new().produce();
	let mut handler = replacement.requests();
	queued(&standby).await.serve(&replacement);
	let request = handler.requested_track().await.unwrap();
	assert_eq!(request.subscription().unwrap().start(), Some(5));
	let track = request.accept(crate::track::Info::timed());
	let preferences = rig.subscription.subscription().prioritized(7);
	rig.subscription.update(preferences).unwrap();
	settle(|| track.subscription().is_some_and(|sub| sub.policy().priority == 7)).await;
	assert_eq!(track.subscription().unwrap().start(), Some(5));
}

/// A route updated in place to a new first hop still serves the same broadcast:
/// the subscription carries on through it, and a new request joins the front.
#[kio::test]
#[cfg(feature = "async")]
async fn a_first_hop_update_keeps_serving() {
	for first in [&[][..], &[0][..], &[10][..]] {
		let (mut rig, server, _source) = ResumeRig::new(first).await;
		let standby = rig.standby(&[10, 20]);
		server.update(RouteInfo::new().with_hops(hops(&[11]))).unwrap();

		let mut group = rig.incumbent_track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"after".as_ref()))
			.unwrap();
		group.finish().unwrap();
		let mut group = next_group(&mut rig.subscription)
			.await
			.expect("the subscription survives the update")
			.expect("track ended early");
		let frame = group.read_frame().await.expect("read frame").expect("frame");
		assert_eq!(&frame.payload[..], b"after", "first hop {first:?}");

		let resolved = rig.producer.consume().request("room/alice", None).await.unwrap();
		assert!(resolved.is_clone(&rig.resolved), "first hop {first:?} left the front");
		assert!(
			standby.poll_requested(&kio::Waiter::noop()).is_pending(),
			"first hop {first:?} moved off a route that still serves"
		);
	}
}

/// A session never subscribes to itself: when the route serving a peer dies, its
/// front never resumes onto a route through that peer, even one from the same
/// publisher. A reader that can see the route resumes there.
#[kio::test]
#[cfg(feature = "async")]
async fn resume_never_routes_through_the_requester() {
	for peer in [Some(origin(7)), None] {
		let producer = origin(1).produce();
		let consumer = match peer {
			Some(peer) => producer.consume().excluding(peer),
			None => producer.consume(),
		};
		let incumbent = producer
			.forward(
				"room",
				RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
			)
			.unwrap();
		// The same publisher, reached through the requesting peer.
		let echo = producer
			.forward(
				"room",
				RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10, 7])),
			)
			.unwrap();

		let pending = consumer.request("room/alice", None);
		let request = queued(&incumbent).await;
		let source = broadcast::Info::new().produce();
		let track = source.create_track("video", crate::track::Info::timed()).unwrap();
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
			.unwrap();
		group.finish().unwrap();
		request.serve(&source);

		let resolved = pending.await.expect("resolves through the incumbent");
		let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
		let mut group = next_group(&mut subscription).await.unwrap().expect("first group");
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");

		// The serving route dies, like a session.
		drop(incumbent);
		drop(source);
		track.abort(Error::Dropped).unwrap();

		match peer {
			Some(_) => {
				let err = next_group(&mut subscription).await.err().expect("subscription ends");
				assert!(matches!(err, Error::Dropped), "unexpected end: {err}");
				assert!(
					echo.poll_requested(&kio::Waiter::noop()).is_pending(),
					"the front asked the requester for its own copy"
				);
			}
			None => {
				let request = queued(&echo).await;
				let replacement = broadcast::Info::new().produce();
				let track = replacement.create_track("video", crate::track::Info::timed()).unwrap();
				let mut group = track.append_next().unwrap();
				group
					.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
					.unwrap();
				group.finish().unwrap();
				request.serve(&replacement);
				let mut group = track.append_next().unwrap();
				group
					.write_frame(Frame::new(group.key_time(), b"resumed".as_ref()))
					.unwrap();
				group.finish().unwrap();

				let mut group = next_group(&mut subscription).await.unwrap().expect("resumed group");
				assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"resumed");
			}
		}
	}
}

/// An anonymous publisher that dies without unannouncing is replaced by the
/// next anonymous session at the same path: a subscriber on a third session
/// gets the newcomer's media immediately, not a lingering dead front.
///
/// The front closes with its last source, so the newcomer attaches a fresh
/// one and the subscriber resolves it without parking.
#[kio::test]
#[cfg(feature = "async")]
async fn anonymous_handoff_serves_the_newcomer_immediately() {
	let producer = origin(1).produce();

	// Session A: an assigned anonymous hop serving the path.
	let server_a = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();

	// Session C: a third anonymous session, excluding the hop the server
	// minted for it, the same split-horizon a live session applies.
	let consumer = producer.consume().excluding(origin(30));
	let pending = consumer.request("room/alice", None);
	let request = queued(&server_a).await;
	let source_a = broadcast::Info::new().produce();
	let track_a = source_a.create_track("video", crate::track::Info::timed()).unwrap();
	let mut group = track_a.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"from-a".as_ref()))
		.unwrap();
	group.finish().unwrap();
	request.serve(&source_a);

	let resolved_a = pending.await.expect("resolves");
	let mut sub_a = resolved_a
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = sub_a
		.recv_group()
		.await
		.expect("recv group")
		.expect("track ended early");
	assert_eq!(
		&group.read_frame().await.expect("read frame").expect("frame").payload[..],
		b"from-a"
	);

	// A dies without an unannounce: the source and its route drop together,
	// the way a lost session retracts rather than sending ANNOUNCE_END.
	drop(track_a);
	drop(source_a);
	drop(server_a);

	// The front closed with A's last source.
	let err = sub_a.recv_group().await.err().expect("front closed");
	assert!(matches!(err, Error::Dropped), "unexpected end: {err}");

	// No stale front at the leaf, and a repeat request does not join the
	// corpse: nothing covers the path, so it is Unroutable rather than
	// parked on a linger or 404 `dropped` from the dead front.
	settle(|| consumer.get_broadcast("room/alice").is_none()).await;
	settle(|| {
		matches!(
			consumer.request("room/alice", None).now_or_never(),
			Some(Err(Error::Stream(crate::StreamError::Unroutable)))
		)
	})
	.await;

	// Session B attaches at the same path. Its front is served immediately.
	let server_b = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[20])))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let request = queued(&server_b).await;
	let source_b = broadcast::Info::new().produce();
	let track_b = source_b.create_track("video", crate::track::Info::timed()).unwrap();
	let mut group = track_b.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"from-b".as_ref()))
		.unwrap();
	group.finish().unwrap();
	request.serve(&source_b);

	let resolved_b = pending.await.expect("B's front is served immediately");
	assert!(
		!resolved_b.is_clone(&resolved_a),
		"B must not splice into A's closed front"
	);

	let mut sub_b = resolved_b
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = sub_b
		.recv_group()
		.await
		.expect("recv group")
		.expect("track ended early");
	assert_eq!(
		&group.read_frame().await.expect("read frame").expect("frame").payload[..],
		b"from-b"
	);
}

#[kio::test]
#[cfg(feature = "async")]
async fn reprice_is_invisible_to_the_subscription() {
	let (rig, incumbent, source) = ResumeRig::new(&[10]).await;

	// A metadata-only reprice of the only route: nothing re-requests and the
	// subscription keeps flowing from the same source.
	incumbent
		.update(RouteInfo::new().with_hops(hops(&[10])).with_cost(9))
		.unwrap();

	let track = source.create_track("audio", crate::track::Info::timed()).unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"steady".as_ref()))
		.unwrap();
	group.finish().unwrap();

	let mut audio = rig
		.resolved
		.track("audio")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe survives the reprice");
	let mut group = audio
		.recv_group()
		.await
		.expect("recv group")
		.expect("track ended early");
	let frame = group.read_frame().await.expect("read frame").expect("frame");
	assert_eq!(&frame.payload[..], b"steady");
}

#[kio::test]
#[cfg(feature = "async")]
async fn a_drain_migrates_before_the_session_dies() {
	let (mut rig, incumbent, source) = ResumeRig::new(&[10]).await;
	let standby_server = rig.standby(&[10, 20]);

	// The serving route drains: ranked last, at its real cost, while its session
	// keeps serving. The front migrates to the standby without waiting for
	// the death.
	incumbent
		.update(
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_draining(true),
		)
		.unwrap();

	assert_resumes(&mut rig, &standby_server).await;

	// The drained source outlived the migration.
	drop(incumbent);
	drop(source);
}

/// A second broadcast at the path under another identity is another identity: new
/// requests resolve it on a fresh front, rather than join the first one's.
#[kio::test]
#[cfg(feature = "async")]
async fn a_newer_local_source_gets_a_fresh_front() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let first = producer.route("room/alice", RouteOptions::default()).unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");

	let second = producer.route("room/alice", RouteOptions::default()).unwrap();
	let again = consumer.request("room/alice", None).await.expect("resolves");
	assert!(!again.is_clone(&resolved));

	// Losing one source leaves the path served; losing both frees it.
	second.broadcast().close();
	settle(|| consumer.get_broadcast("room/alice").is_some()).await;
	first.broadcast().close();
	settle(|| consumer.get_broadcast("room/alice").is_none()).await;

	// The path is free again for a fresh broadcast.
	let _third = producer.route("room/alice", RouteOptions::default()).unwrap();
	assert!(consumer.get_broadcast("room/alice").is_some());
}

/// A front still resolving an identity that another has since beaten takes no new
/// requester: it may already hold the beaten identity's source, and would hand it to a
/// request that saw it lose, which no later announcement corrects.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_skips_a_front_resolving_a_beaten_identity() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();

	// The front selected the covering route and waits on its answer.
	let pending = consumer.request("room/alice", None);
	let _request = queued(&server).await;

	// The exact path beats the covering route before the front resolves.
	let _winner = producer.route("room/alice", RouteOptions::default()).unwrap();
	let again = consumer.request("room/alice", None).await.expect("resolves");
	let first = pending.await.expect("the first front moves to the winner");
	assert!(!again.is_clone(&first), "joined a front resolving the beaten route");
}

/// A front that moved to the new winner before resolving takes requesters for it, so
/// they share it rather than each minting a front on the winner.
#[kio::test]
#[cfg(feature = "async")]
async fn a_request_joins_a_front_resolving_the_winner() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let covering = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let pending = consumer.request("room/alice", None);
	let _beaten = queued(&covering).await;

	// The exact path wins, and the front asks it in turn.
	let exact = producer
		.forward("room/alice", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let request = queued(&exact).await;
	let again = consumer.request("room/alice", None);

	let upstream = broadcast::Info::new().produce();
	request.serve(&upstream);
	let first = pending.await.expect("resolves");
	let again = again.await.expect("resolves");
	assert!(
		again.is_clone(&first),
		"a request skipped the front resolving its winner"
	);
}

/// The publisher finishes a track, then its broadcast. A subscription already in
/// flight must conclude normally: the track's last group, then the end. moq-lite,
/// ANNOUNCE_END: "Retraction does not disturb subscriptions already in flight,
/// which conclude normally with SUBSCRIBE_END."
///
/// The runtime is single-threaded and the publisher's whole ending has no await in
/// it, so the outcome does not depend on timing.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_broadcast_concludes_in_flight_subscriptions() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();

	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	// A textbook clean end, innermost first: the group, the track, the broadcast.
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"tail".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let track = track.finish().unwrap();
	drop(track);
	broadcast.broadcast().close();

	let mut group = next_group(&mut subscription)
		.await
		.expect("a cleanly finished track was served as an error")
		.expect("the track ended before its last group");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"tail");
	drop(group);

	let end = next_group(&mut subscription)
		.await
		.expect("a cleanly finished track ended as an error");
	assert!(end.is_none(), "a group followed the final one");
}

/// A peer starts reading before its own route arrives. Losing the direct route must
/// drain the publisher's open group without ever asking the reader for it back.
#[kio::test]
#[cfg(feature = "async")]
async fn a_late_echo_cannot_replace_a_draining_publisher() {
	for link in [Link::Peer, Link::Upstream] {
		let producer = origin(1).produce();
		let consumer = producer.clone().with_link(link).consume().excluding(origin(7));
		let route = RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10]));
		let direct = producer.forward("room", route.clone()).unwrap();
		let pending = consumer.request("room/alice", None);
		let source = broadcast::Info::new().produce();
		let track = source.create_track("video", crate::track::Info::timed()).unwrap();
		queued(&direct).await.serve(&source);
		let resolved = pending.await.unwrap();
		let mut sub = resolved.track("video").unwrap().subscribe(None).await.unwrap();
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"head".as_ref()))
			.unwrap();
		let mut read = next_group(&mut sub).await.unwrap().unwrap();
		assert_eq!(&read.read_frame().await.unwrap().unwrap().payload[..], b"head");

		let echo = producer
			.forward("room", route.with_via(origin(7)).with_cost(2))
			.unwrap();
		drop(direct);
		settle(|| {
			assert!(
				echo.poll_requested(&kio::Waiter::noop()).is_pending(),
				"asked {link:?} for its own feed"
			);
			resolved.is_closed()
		})
		.await;
		group
			.write_frame(Frame::new(group.key_time(), b"tail".as_ref()))
			.unwrap();
		group.finish().unwrap();
		drop(track.finish().unwrap());
		assert_eq!(&read.read_frame().await.unwrap().unwrap().payload[..], b"tail");
		assert!(read.read_frame().await.unwrap().is_none());
		assert!(next_group(&mut sub).await.unwrap().is_none());
	}
}

/// A route served from upstream is retracted (what the lite subscriber does on
/// ANNOUNCE_END: finish the source it minted, drop the route) while the track's
/// last group and end are still on their way. The subscription already in flight
/// must still conclude normally. moq-lite, ANNOUNCE_END: "Retraction does not
/// disturb subscriptions already in flight, which conclude normally with
/// SUBSCRIBE_END."
#[kio::test]
#[cfg(feature = "async")]
async fn a_retracted_route_concludes_in_flight_subscriptions() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();

	let pending = consumer.request("room/alice", None);
	let request = queued(&server).await;
	let source = broadcast::Info::new().produce();
	let track = source.create_track("video", crate::track::Info::timed()).unwrap();
	request.serve(&source);

	let resolved = pending.await.expect("resolves");
	let mut subscription = resolved
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");

	// ANNOUNCE_END overtakes the track's end: the route is retracted, and the front
	// has acted on it, before the track's last group and end arrive.
	source.close();
	drop(server);
	settle(|| resolved.is_closed()).await;
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"tail".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let track = track.finish().unwrap();
	drop(track);

	let mut group = next_group(&mut subscription)
		.await
		.expect("a retracted route's track was served as an error")
		.expect("the track ended before its last group");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"tail");
	drop(group);

	let end = next_group(&mut subscription)
		.await
		.expect("a cleanly finished track ended as an error");
	assert!(end.is_none(), "a group followed the final one");
}

/// A standing route outlives the source it produced: the front ends instead of
/// asking that route for the broadcast that just closed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_closed_source_is_not_requested_again_from_its_standing_route() {
	let producer = origin(1).produce();
	let server = producer
		.forward("room", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let source = broadcast::Info::new().produce();
	queued(&server).await.serve(&source);
	let resolved = pending.await.unwrap();

	source.close();
	settle(|| resolved.is_closed()).await;
	assert!(
		server.poll_requested(&kio::Waiter::noop()).is_pending(),
		"the closed source was requested again"
	);
}

/// An origin front drops the source track as soon as its last reader leaves,
/// so the publisher's demand goes unwanted far below `track::IDLE_LINGER`.
/// Cached groups stay on the front for the linger; a returning reader
/// replays them and asks the source again for groups past that edge.
#[kio::test]
#[cfg(feature = "async")]
async fn origin_front_drops_the_source_when_unused() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"cached".as_ref()))
		.unwrap();
	group.finish().unwrap();

	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"cached");
	drop(group);
	drop(subscription);

	kio::clock::timeout(Duration::from_secs(1), track.demand().until(|wanted| !wanted))
		.await
		.expect("source unused should resolve far below track::IDLE_LINGER")
		.expect("source closed");

	// Cached groups stay on the front for the linger; a returning reader
	// replays them without waiting out the window.
	let mut again = resolved
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)))
		.await
		.expect("resubscribe");
	let mut group = kio::clock::timeout(Duration::from_secs(1), again.recv_group())
		.await
		.expect("cached group is still on the front")
		.expect("recv group")
		.expect("track ended early");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"cached");

	kio::clock::timeout(Duration::from_secs(1), track.demand().until(|wanted| wanted))
		.await
		.expect("returning reader re-splices the source")
		.expect("source closed");

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"live".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = kio::clock::timeout(Duration::from_secs(1), again.recv_group())
		.await
		.expect("groups past the cached edge come from the re-splice")
		.expect("recv group")
		.expect("track ended early");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"live");
}

/// A reader still holding an open group after its track goes unread gets the rest
/// of the group: parking the track reads no new group, but the upstream stays
/// subscribed until the held one ends.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_group_continues_after_its_track_goes_unread() {
	let producer = origin(1).produce();
	let server = producer
		.forward("live", RouteInfo::new().with_hops(hops(&[10])))
		.unwrap();
	let pending = producer.consume().request("live", None);
	let source = broadcast::Info::new().produce();
	let track = source.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&server).await.serve(&source);
	let resolved = pending.await.unwrap();

	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut writing = track.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), b"head".as_ref()))
		.unwrap();
	let mut reading = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&reading.read_frame().await.unwrap().unwrap().payload[..], b"head");

	drop(subscription);
	kio::clock::sleep(Duration::from_millis(10)).await;
	writing
		.write_frame(Frame::new(writing.key_time(), b"tail".as_ref()))
		.unwrap();
	writing.finish().unwrap();

	let tail = kio::clock::timeout(Duration::from_secs(1), reading.read_frame())
		.await
		.expect("the held group lost its source")
		.unwrap()
		.expect("the group ended early");
	assert_eq!(&tail.payload[..], b"tail");
	let end = kio::clock::timeout(Duration::from_secs(1), reading.read_frame()).await;
	assert!(matches!(end, Ok(Ok(None))), "the group should finish: {end:?}");
	kio::clock::timeout(Duration::from_secs(1), track.demand().until(|wanted| !wanted))
		.await
		.expect("the front lets the source go once the held group ends")
		.expect("source closed");
}

/// A source that aborts one group while its track carries on ends that group for
/// the reader too, rather than leaving it waiting for a route change that never
/// comes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_group_the_source_aborts_ends_while_the_track_lives() {
	let producer = origin(1).produce();
	let broadcast = producer.route("live", RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = producer.consume().request("live", None).await.unwrap();
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();

	let mut aborted = track.append_next().unwrap();
	aborted
		.write_frame(Frame::new(aborted.key_time(), b"head".as_ref()))
		.unwrap();
	let mut reading = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&reading.read_frame().await.unwrap().unwrap().payload[..], b"head");
	aborted
		.handle()
		.abort(Error::Stream(crate::StreamError::Cancel))
		.unwrap();

	let end = kio::clock::timeout(Duration::from_secs(1), reading.read_frame()).await;
	assert!(matches!(end, Ok(Err(_))), "the group should fail: {end:?}");

	// The track carries on.
	let mut next = track.append_next().unwrap();
	next.write_frame(Frame::new(next.key_time(), b"next".as_ref())).unwrap();
	next.finish().unwrap();
	let mut group = kio::clock::timeout(Duration::from_secs(1), subscription.recv_group())
		.await
		.expect("the next group")
		.unwrap()
		.unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"next");
}

/// A front serving from another front still drops upstream on the unused edge,
/// so the publisher's demand goes unwanted far below `track::IDLE_LINGER` through
/// the whole chain, and a returning reader reaches the publisher's cache afresh.
#[kio::test]
#[cfg(feature = "async")]
async fn chained_front_drops_the_source_when_unused() {
	let leaf = origin(1).produce();
	let leaf_consumer = leaf.consume();

	let broadcast = leaf.route("room/alice", RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"cached".as_ref()))
		.unwrap();
	group.finish().unwrap();

	// The leaf's front view, which the next front serves from.
	let leaf_front = leaf_consumer.request("room/alice", None).await.expect("resolves");

	let mid = origin(2).produce();
	let mid_server = mid.forward("room", RouteInfo::new().with_hops(hops(&[10]))).unwrap();
	let mid_pending = mid.consume().request("room/alice", None);
	queued(&mid_server).await.serve(&leaf_front);
	let mid_resolved = mid_pending.await.expect("mid resolves");

	let edge = origin(3).produce();
	let edge_server = edge.forward("room", RouteInfo::new().with_hops(hops(&[20]))).unwrap();
	let edge_pending = edge.consume().request("room/alice", None);
	queued(&edge_server).await.serve(&mid_resolved);
	let edge_resolved = edge_pending.await.expect("edge resolves");

	let mut subscription = edge_resolved
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"cached");
	drop(group);
	drop(subscription);

	kio::clock::timeout(Duration::from_secs(5), track.demand().until(|wanted| !wanted))
		.await
		.expect("chained unused should resolve far below track::IDLE_LINGER")
		.expect("source closed");

	// A budget spanning the cache, so the returning reader replays it.
	let mut subscription = edge_resolved
		.track("video")
		.unwrap()
		.subscribe(track::Subscription::default().with_max(Duration::from_secs(3600)))
		.await
		.expect("resubscribe");
	kio::clock::timeout(Duration::from_secs(5), track.demand().until(|wanted| wanted))
		.await
		.expect("resubscribe should reach the leaf")
		.expect("source open");
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"live".as_ref()))
		.unwrap();
	group.finish().unwrap();
	// Both held at once, the newest goes first.
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"live");
	drop(group);
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"cached");
	drop(group);
	drop(subscription);

	kio::clock::timeout(Duration::from_secs(5), track.demand().until(|wanted| !wanted))
		.await
		.expect("second chained unused should resolve far below track::IDLE_LINGER")
		.expect("source closed");

	// A group the leaf produced while every front was parked: the fetch re-splices
	// each hop to reach the leaf.
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"fetched".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let fetch = edge_resolved.track("video").unwrap().fetch_group(2, None);
	let mut fetch = std::pin::pin!(fetch);
	assert!(
		futures_util::poll!(fetch.as_mut()).is_pending(),
		"fetch should re-splice"
	);
	kio::clock::timeout(Duration::from_secs(5), track.demand().until(|wanted| wanted))
		.await
		.expect("fetch should reach the leaf")
		.expect("source open");
	let mut group = kio::clock::timeout(Duration::from_secs(5), fetch)
		.await
		.expect("re-spliced source should answer the fetch")
		.expect("fetch succeeds");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"fetched");
}

/// A newer local source wins dispatch the moment it attaches, but one whose copy
/// of the track carries different metadata is refused: the incumbent keeps
/// serving, and the refusal is never retried once the incumbent leaves.
#[kio::test]
#[cfg(feature = "async")]
async fn incompatible_local_source_keeps_the_incumbent() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	let first = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let track = first
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");

	// The newest source is dispatched the track, and refused for its metadata.
	let second = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let _incompatible = second
		.broadcast()
		.create_track("video", track::Info::default().with_timescale(crate::Timescale::MICRO))
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}

	// Still spliced to the incumbent, still delivering.
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"still".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"still");

	// The incumbent leaving exhausts the table: the refusal is never retried.
	drop(track);
	first.broadcast().close();
	assert!(matches!(
		subscription.recv_group().await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
}

/// A remote front serving "room/alice" with one read track, "video", whose first
/// group was delivered. Returns the producer, the incumbent's track, and the reader.
#[cfg(feature = "async")]
async fn remote_front() -> (Producer, Claim, broadcast::Producer, track::Producer, track::Subscriber) {
	let producer = origin(1).produce();
	let server = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
		)
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let old = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = old.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = next_group(&mut subscription).await.unwrap().expect("first group");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");
	(producer, server, upstream, old, subscription)
}

/// A route replaces the claim and withdraws, leaving its accepted copy open. The front falls back to
/// the claim, whose copy holds only what the track already read, as one of a silent session does: the
/// withdrawn copy is read until that one delivers, or until it fails.
#[kio::test]
#[cfg(feature = "async")]
async fn a_withdrawn_copy_is_read_until_the_fallback_delivers() {
	for fails in [false, true] {
		let (producer, _server, _upstream, old, mut subscription) = remote_front().await;
		let write = |copy: &track::Producer, payload: &'static [u8]| {
			let mut group = copy.append_next().unwrap();
			group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
			group.finish().unwrap();
		};
		let mut read = async |want: &str| {
			let mut group = kio::clock::timeout(Duration::from_secs(1), next_group(&mut subscription))
				.await
				.unwrap_or_else(|_| panic!("{want} never came (fails={fails})"))
				.unwrap()
				.expect("a group");
			let frame = group.read_frame().await.unwrap().unwrap();
			assert_eq!(std::str::from_utf8(&frame.payload).unwrap(), want);
		};
		let newcomer = producer
			.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
			.unwrap();
		let new = (newcomer.broadcast())
			.create_track("video", crate::track::Info::timed())
			.unwrap();
		write(&new, b"before");
		newcomer.announce().unwrap();
		write(&new, b"one");
		read("one").await;

		newcomer.broadcast().close();
		kio::clock::sleep(Duration::from_millis(100)).await;
		write(&new, b"two");
		read("two").await;

		if fails {
			new.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		}
		// The withdrawn copy is quiet or gone, and the claim catches up.
		for payload in [&b"one"[..], b"two", b"three"] {
			write(&old, payload);
		}
		read("three").await;
	}
}

/// As above, but the withdrawn copy finishes the track, which ends it whatever the claim holds.
#[kio::test]
#[cfg(feature = "async")]
async fn a_withdrawn_copy_ends_the_track_past_its_fallback() {
	let (producer, _server, _upstream, _old, mut subscription) = remote_front().await;
	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let new = (newcomer.broadcast())
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let write = |payload: &'static [u8]| {
		let mut group = new.append_next().unwrap();
		group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
		group.finish().unwrap();
	};
	write(b"before");
	newcomer.announce().unwrap();
	write(b"one");
	next_group(&mut subscription).await.unwrap().expect("a group");

	newcomer.broadcast().close();
	kio::clock::sleep(Duration::from_millis(100)).await;
	drop(new.finish().unwrap());
	let end = kio::clock::timeout(Duration::from_secs(1), next_group(&mut subscription)).await;
	assert!(end.expect("the end never came").unwrap().is_none());
}

/// As above, but both copies hold the same open group, and the claim only writes on in it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_withdrawn_copy_is_read_until_the_fallback_extends_its_group() {
	let (producer, _server, _upstream, old, mut subscription) = remote_front().await;
	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let new = (newcomer.broadcast())
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let write = |group: &mut crate::group::Producer, payload: &'static [u8]| {
		group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
	};
	let mut group = new.append_next().unwrap();
	write(&mut group, b"before");
	group.finish().unwrap();
	newcomer.announce().unwrap();
	let mut group = new.append_next().unwrap();
	write(&mut group, b"one");
	let mut reading = next_group(&mut subscription).await.unwrap().expect("a group");
	let frame = reading.read_frame().await.unwrap().unwrap();
	assert_eq!(&frame.payload[..], b"one");
	let mut behind = old.append_next().unwrap();
	write(&mut behind, b"one");

	newcomer.broadcast().close();
	kio::clock::sleep(Duration::from_millis(100)).await;
	write(&mut behind, b"more");
	let frame = kio::clock::timeout(Duration::from_secs(1), reading.read_frame())
		.await
		.expect("the claim's frame never came")
		.unwrap()
		.unwrap();
	assert_eq!(&frame.payload[..], b"more");
}

/// The only route keeps cancelling its copy of the track after replaying the group the last one
/// delivered, as a subscription that loses the proof for its groups every time does. A replay is
/// no progress, so the route is asked once more and the track ends rather than being asked forever.
#[kio::test]
#[cfg(feature = "async")]
async fn a_route_that_keeps_cancelling_a_replay_ends_the_track() {
	let (_producer, _server, upstream, old, mut subscription) = remote_front().await;
	let mut handler = upstream.requests();
	old.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();

	let ended = next_group(&mut subscription);
	let serve = async {
		let mut asked = 0;
		while let Ok(request) = kio::clock::timeout(Duration::from_secs(1), handler.requested_track()).await {
			asked += 1;
			assert!(asked < 10, "the route is asked forever");
			let copy = request.expect("request").accept(crate::track::Info::timed());
			let mut group = copy.append_next().unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
				.unwrap();
			group.finish().unwrap();
			// Let the front read from the copy before it dies.
			for _ in 0..10 {
				kio::clock::sim::yield_now().await;
			}
			copy.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		}
		asked
	};
	let (ended, asked) = futures_util::future::join(ended, serve).await;
	assert!(
		matches!(ended, Err(Error::Stream(crate::StreamError::Cancel))),
		"the track ends with the loss"
	);
	assert_eq!(asked, 1);
}

/// A local newcomer takes over while its answer for "video" is pending, so the track
/// drains the incumbent. The reader leaves: the incumbent's copy is dropped at once,
/// like any unread track's, not held until the linger.
#[kio::test]
#[cfg(feature = "async")]
async fn an_unread_draining_track_releases_the_old_source() {
	let (producer, _server, _upstream, old, subscription) = remote_front().await;

	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = newcomer.broadcast().requests();
	newcomer.announce().unwrap();
	let _unanswered = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the newcomer")
		.expect("request");

	drop(subscription);
	kio::clock::timeout(Duration::from_secs(1), old.demand().until(|wanted| !wanted))
		.await
		.expect("the draining source stays subscribed with nobody reading")
		.expect("open");
}

/// A fetch holds a finished track whose group its route lost, and the replacement neither
/// has the track nor takes requests: refused at the lookup itself, that concludes the
/// track as a refused query would, so the fetch fails rather than wait out its budget.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_tracks_fetch_fails_when_the_replacement_lacks_the_track() {
	let producer = origin(1).produce();
	let server = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
		)
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let old = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	let fills = old.requests();
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let video = resolved.track("video").unwrap();
	let mut open = old.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), b"a".as_ref())).unwrap();
	let finished = old.finish().unwrap();
	let mut fetched = video.fetch_group(0, None).await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"a");

	// The route loses the rest of the group and refuses to fill it.
	open.handle().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	assert!(fetched.read_frame().now_or_never().is_none());
	let request = kio::clock::timeout(Duration::from_secs(1), fills.requested_fill_group())
		.await
		.expect("the fetch asked the route to fill the group")
		.expect("request");
	request.reject(Error::Stream(crate::StreamError::Cancel));
	drop((fills, finished));
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert!(
		fetched.read_frame().now_or_never().is_none(),
		"the fetch waits for another route"
	);

	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let _other = newcomer
		.broadcast()
		.create_track("audio", crate::track::Info::timed())
		.unwrap();
	newcomer.announce().unwrap();
	let res = kio::clock::timeout(Duration::from_secs(1), fetched.read_frame())
		.await
		.expect("the fetch fails once the replacement refused the track");
	assert!(res.is_err(), "{res:?}");
}

/// A finished track that something still reads outlives its linger, so a replacement
/// route is still asked for it, for a read that has to move off a dying route. Once
/// nothing holds it, it lingers and is forgotten as before.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_finished_track_outlives_its_linger() {
	let (producer, _server, _upstream, old, mut subscription) = remote_front().await;
	drop(old.finish().unwrap());
	assert!(matches!(next_group(&mut subscription).await, Ok(None)));

	// Held past the linger: a replacement is asked for the track.
	kio::clock::sleep(Duration::from_secs(60)).await;
	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = newcomer.broadcast().requests();
	newcomer.announce().unwrap();
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front rerouted the held track")
		.expect("request");
	assert_eq!(request.name(), "video");
	drop(request);

	// Unheld, it is forgotten after the linger: a later route is asked nothing.
	drop(subscription);
	kio::clock::sleep(Duration::from_secs(60)).await;
	drop(newcomer);
	let third = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = third.broadcast().requests();
	third.announce().unwrap();
	assert!(
		kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
			.await
			.is_err(),
		"an unheld finished track was rerouted after its linger"
	);
}

/// The newcomer answers "video" with matching metadata but aborts before delivering a
/// group: before the front polls the answer, after it does, or after the incumbent
/// finished. Each is a refusal, so the incumbent keeps serving and its clean end is the
/// track's, not the newcomer's error.
#[kio::test]
#[cfg(feature = "async")]
async fn a_replacement_aborted_without_history_keeps_the_incumbent() {
	for timing in ["unread", "read", "finished"] {
		let (producer, _server, _upstream, old, mut subscription) = remote_front().await;
		let newcomer = producer
			.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
			.unwrap();
		let mut handler = newcomer.broadcast().requests();
		newcomer.announce().unwrap();
		let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
			.await
			.expect("the front asked the newcomer")
			.expect("request");
		let mut replacement = Some(request.accept(crate::track::Info::timed()));
		let mut abort = || {
			replacement
				.take()
				.unwrap()
				.abort(Error::Stream(crate::StreamError::App(7)))
				.unwrap()
		};
		if timing == "unread" {
			abort();
		}
		for _ in 0..10 {
			kio::clock::sim::yield_now().await;
		}
		if timing == "read" {
			abort();
			for _ in 0..10 {
				kio::clock::sim::yield_now().await;
			}
		}

		let mut group = old.append_next().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"still".as_ref()))
			.unwrap();
		group.finish().unwrap();
		let mut old = Some(old);
		let _finished = (timing == "finished").then(|| {
			let finished = old.take().unwrap().finish().unwrap();
			abort();
			finished
		});
		let mut group = next_group(&mut subscription)
			.await
			.expect("the incumbent keeps serving")
			.expect("track open");
		assert_eq!(
			&group.read_frame().await.unwrap().unwrap().payload[..],
			b"still",
			"{timing}"
		);
		let _old = old.map(|old| old.finish().unwrap());
		assert!(matches!(next_group(&mut subscription).await, Ok(None)), "{timing}");
	}
}

/// The serving route is withdrawn while its copy of the track is still open, and the
/// next route for the same publisher no longer has the broadcast: its refusal must not
/// end the track, which takes the incumbent's remaining groups and clean end.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refused_replacement_keeps_a_withdrawn_incumbent_open() {
	// The incumbent arrives from relay 2, a stale standby from relay 3, both for
	// publisher 9, so withdrawing relay 2 leaves the standby standing.
	let producer = origin(1).produce();
	let server = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[9, 2])),
		)
		.unwrap();
	let standby = producer
		.forward(
			"room",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[9, 5, 3])),
		)
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let old = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = old.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = next_group(&mut subscription).await.unwrap().expect("first group");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");

	// The peer withdraws the broadcast: the route retracts and its source closes,
	// while the subscription already in flight stays open.
	server.withdrawn();
	upstream.close();

	let successor = broadcast::Info::new().produce();
	let mut handler = successor.requests();
	queued(&standby).await.serve(&successor);
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the standby")
		.expect("request");
	request.reject(Error::Stream(crate::StreamError::Unroutable));
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}

	let mut group = old.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"last".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = next_group(&mut subscription)
		.await
		.expect("the incumbent keeps serving")
		.expect("track open");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"last");

	let _old = old.finish().unwrap();
	let end = next_group(&mut subscription)
		.await
		.map(|group| group.map(|group| group.start));
	assert!(matches!(end, Ok(None)), "the incumbent's clean end, not {end:?}");
}

/// The incumbent finishes and the newcomer aborts before its first group: a reader whose
/// range starts past the last group, which contains its start, and one joining while the
/// newcomer is awaited, each read that group and end cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn readers_owed_nothing_below_the_incumbents_end_end_cleanly() {
	let (producer, _server, _upstream, old, _subscription) = remote_front().await;
	let resolved = producer.consume().request("room/alice", None).await.unwrap();
	let video = resolved.track("video").unwrap();
	let mut group = old.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"last".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut later = video
		.subscribe(crate::track::Subscription {
			ranges: vec![crate::track::Range {
				start: crate::track::Start::Time(3),
				end: None,
				..Default::default()
			}],
			..Default::default()
		})
		.await
		.unwrap();

	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = newcomer.broadcast().requests();
	newcomer.announce().unwrap();
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the newcomer")
		.expect("request");
	let replacement = request.accept(crate::track::Info::timed());
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	let mut joiner = video.subscribe(None).await.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	let _old = old.finish().unwrap();
	replacement.abort(Error::Stream(crate::StreamError::App(7))).unwrap();

	for reader in [&mut later, &mut joiner] {
		let mut group = next_group(reader)
			.await
			.expect("the incumbent's latest group")
			.expect("track open");
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"last");
		assert!(matches!(next_group(reader).await, Ok(None)));
	}
}

/// A fetch must move to the replacement even when its query asks for no groups,
/// both after the last subscriber leaves and while a bounded reader stays subscribed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_replacement_with_no_groups_requested_takes_over_fetches() {
	for bounded in [false, true] {
		let (producer, _server, _upstream, old, mut subscription) = remote_front().await;
		let resolved = producer.consume().request("room/alice", None).await.unwrap();
		let video = resolved.track("video").unwrap();
		let old_fills = old.requests();
		let mut fetching = video.fetch_group(1, None);
		assert!((&mut fetching).now_or_never().is_none());
		let _pending = old_fills.requested_fill_group().await.unwrap();
		if bounded {
			// Group 0 was already read. The switch will resume at group 2.
			write_group(&old, 2, b"two");
			subscription
				.update(track::Subscription::default().with_ranges([track::Range::groups(0..1)]))
				.unwrap();
		} else {
			drop(subscription);
		}

		let newcomer = producer
			.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
			.unwrap();
		let mut handler = newcomer.broadcast().requests();
		newcomer.announce().unwrap();
		let request = handler.requested_track().await.unwrap();
		let replacement = request.accept(track::Info::timed());
		let fills = replacement.requests();
		let mut asked = None;
		settle(|| {
			assert!((&mut fetching).now_or_never().is_none());
			asked = fills.requested_fill_group().now_or_never();
			asked.is_some()
		})
		.await;
		let fill = asked.unwrap().unwrap();
		assert_eq!(fill.key(), 1);
		let mut group = fill.accept(None).unwrap().unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"one".as_ref()))
			.unwrap();
		group.finish().unwrap();
		let mut fetched = fetching.await.unwrap();
		assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"one");
	}
}

/// While the front waits for the newcomer's first group, a reader changing its
/// preferences reaches the newcomer's copy, which may otherwise never send that group.
#[kio::test]
#[cfg(feature = "async")]
async fn an_awaited_replacement_follows_the_readers_demand() {
	let (producer, _server, _upstream, _old, mut subscription) = remote_front().await;

	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = newcomer.broadcast().requests();
	newcomer.announce().unwrap();
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the newcomer")
		.expect("request");
	let replacement = request.accept(crate::track::Info::timed());
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert_eq!(
		replacement.subscription().map(|wanted| wanted.policy().priority),
		Some(0)
	);

	subscription.update(subscription.subscription().prioritized(9)).unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert_eq!(
		replacement.subscription().map(|wanted| wanted.policy().priority),
		Some(9)
	);
}

/// Before the incumbent delivered anything, the newcomer answers "video" with matching
/// metadata and then finishes without a group: a deliberate end of the broadcast's
/// track, so the track ends rather than the front waiting on a group that never comes.
#[kio::test]
#[cfg(feature = "async")]
async fn a_replacement_finished_without_a_group_ends_the_track() {
	let producer = origin(1).produce();
	let server = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
		)
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let _old = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();

	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = newcomer.broadcast().requests();
	newcomer.announce().unwrap();
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the newcomer")
		.expect("request");
	let replacement = request.accept(crate::track::Info::timed());
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	let replacement = replacement.finish().unwrap();

	assert!(matches!(next_group(&mut subscription).await, Ok(None)));
	drop(replacement);
}

/// The newcomer is asked while only an info lookup wants "video", so its copy has no
/// subscription. A live reader joining while the front waits on its first group
/// subscribes it, or that group may never come.
#[kio::test]
#[cfg(feature = "async")]
async fn an_awaited_replacement_asked_without_readers_subscribes_when_one_joins() {
	let (producer, _server, _upstream, _old, subscription) = remote_front().await;
	let resolved = producer.consume().request("room/alice", None).await.unwrap();
	let video = resolved.track("video").unwrap();
	let _info = video.info();
	drop(subscription);
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}

	let newcomer = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = newcomer.broadcast().requests();
	newcomer.announce().unwrap();
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the newcomer")
		.expect("request");
	let replacement = request.accept(crate::track::Info::timed());
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert!(replacement.subscription().is_none(), "nobody reads the track yet");

	let _again = video.subscribe(None).await.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert!(
		replacement.subscription().is_some(),
		"the awaited copy never got the reader's demand"
	);
}

/// The newcomer refuses "video", so the track drains the incumbent. The reader leaves
/// (the park drops the incumbent's copy), a third source that also lacks the track
/// takes over, and the reader returns: it gets an outcome rather than waiting on the
/// dropped copy.
#[kio::test]
#[cfg(feature = "async")]
async fn a_returning_reader_is_not_stranded_on_a_dropped_copy() {
	let (producer, _server, upstream, old, mut subscription) = remote_front().await;
	let resolved = producer.consume().request("room/alice", None).await.unwrap();

	// No handler and no track: refuses "video" with NotFound.
	let _second = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	let mut group = old.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"draining".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = next_group(&mut subscription).await.unwrap().expect("draining group");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"draining");
	drop(group);

	drop(subscription);
	kio::clock::timeout(Duration::from_secs(1), old.demand().until(|wanted| !wanted))
		.await
		.expect("parked")
		.expect("open");

	let _third = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}

	let mut again = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = old.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"after".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let outcome = kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			match again.recv_group().await {
				Ok(Some(mut group)) => {
					if &group.read_frame().await.unwrap().unwrap().payload[..] == b"after" {
						return Ok(());
					}
				}
				Ok(None) => return Ok(()),
				Err(err) => return Err(err),
			}
		}
	})
	.await;
	assert!(outcome.is_ok(), "the returning reader waits on a copy the park dropped");
	drop(upstream);
}

/// The reader leaves, parking the track. A fetch of a whole group the parked copy
/// caches answers at once, without the front serving the copy again; an open group
/// still waits on the front, and is served once the copy is back.
#[kio::test]
#[cfg(feature = "async")]
async fn a_parked_track_serves_whole_groups_from_its_copy() {
	let (producer, _server, _upstream, old, subscription) = remote_front().await;
	let resolved = producer.consume().request("room/alice", None).await.unwrap();
	let mut open = old.append_next().unwrap();
	open.write_frame(Frame::new(open.key_time(), b"open".as_ref())).unwrap();
	drop(subscription);
	kio::clock::timeout(Duration::from_secs(1), old.demand().until(|wanted| !wanted))
		.await
		.expect("parked")
		.expect("open");

	let track = resolved.track("video").unwrap();
	let mut whole = track
		.fetch_group(0, None)
		.now_or_never()
		.expect("a whole group needs no front")
		.unwrap();
	assert_eq!(&whole.read_frame().await.unwrap().unwrap().payload[..], b"before");

	let mut fetching = track.fetch_group(1, None);
	assert!(
		(&mut fetching).now_or_never().is_none(),
		"an open group needs the route"
	);
	open.finish().unwrap();
	let mut group = fetching.await.unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"open");
}

/// A new source takes over a parked track: a whole group its old copy caches is no
/// longer served from that copy, but asked of the new route, which lacks it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_new_source_unparks_the_old_copy() {
	let (producer, _server, _upstream, old, subscription) = remote_front().await;
	let resolved = producer.consume().request("room/alice", None).await.unwrap();
	drop(subscription);
	kio::clock::timeout(Duration::from_secs(1), old.demand().until(|wanted| !wanted))
		.await
		.expect("parked")
		.expect("open");

	let newcomer = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let _video = newcomer
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}

	let mut fetching = resolved.track("video").unwrap().fetch_group(0, None);
	assert!(
		(&mut fetching).now_or_never().is_none(),
		"served from the detached copy"
	);
	assert!(matches!(
		fetching.await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

/// A newer local source's copy of "video" is refused for its metadata while the
/// incumbent keeps serving: the refused copy is let go, not kept subscribed.
#[kio::test]
#[cfg(feature = "async")]
async fn a_refused_copy_is_not_kept_subscribed() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let first = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let track = first
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");

	let second = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let incompatible = second
		.broadcast()
		.create_track("video", track::Info::default().with_timescale(crate::Timescale::MICRO))
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert!(
		!incompatible.demand().is_wanted(),
		"the refused copy is still subscribed"
	);

	// The refusal happened: the incumbent leaving surfaces it.
	drop(track);
	first.broadcast().close();
	assert!(matches!(
		subscription.recv_group().await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
}

/// As above, the newer source's copy was refused and the incumbent keeps serving.
/// Then both withdraw and the front ends: the track in flight carries on with the
/// incumbent, never the refused copy.
#[kio::test]
#[cfg(feature = "async")]
async fn the_end_never_feeds_a_refused_copy() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let first = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let track = first
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");
	drop(group);

	let second = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let incompatible = second
		.broadcast()
		.create_track("video", track::Info::default().with_timescale(crate::Timescale::MICRO))
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}

	first.withdraw();
	second.withdraw();
	settle(|| resolved.is_closed()).await;

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"still".as_ref()))
		.unwrap();
	group.finish().unwrap();
	for payload in [b"wrong0".as_ref(), b"wrong1".as_ref()] {
		let mut group = incompatible.append_next().unwrap();
		group.write_frame(Frame::new(group.key_time(), payload)).unwrap();
		group.finish().unwrap();
	}

	let mut group = next_group(&mut subscription)
		.await
		.expect("the in-flight track carries on")
		.expect("track ended early");
	let frame = group.read_frame().await.unwrap().unwrap();
	assert_eq!(
		&frame.payload[..],
		b"still",
		"the front's end spliced the copy it refused"
	);
}

/// The track drains the incumbent while a newer source's answer is pending, then both
/// withdraw and the front ends: the track carries on with the incumbent's copy rather
/// than the unanswered one.
#[kio::test]
#[cfg(feature = "async")]
async fn the_end_keeps_the_copy_still_serving() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let first = producer
		.route("room/alice", RouteOptions::default().with_identity(identity(), 0))
		.unwrap();
	let track = first
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let mut subscription = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"before".as_ref()))
		.unwrap();
	group.finish().unwrap();
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"before");
	drop(group);

	let second = producer
		.route("room/alice", RouteOptions::hidden().with_identity(identity(), 0))
		.unwrap();
	let mut handler = second.broadcast().requests();
	second.announce().unwrap();
	let request = kio::clock::timeout(Duration::from_secs(1), handler.requested_track())
		.await
		.expect("the front asked the newcomer")
		.expect("request");

	first.withdraw();
	second.withdraw();
	settle(|| resolved.is_closed()).await;

	let mut group = track.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), b"still".as_ref()))
		.unwrap();
	group.finish().unwrap();
	request.reject(Error::Stream(crate::StreamError::NotFound));

	let mut group = next_group(&mut subscription)
		.await
		.expect("the in-flight track carries on")
		.expect("track ended early");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"still");
}

#[kio::test]
async fn multiple_scopes_present_one_broad_prefix() {
	let producer = origin(1).produce();
	let _a = producer.announce("", RouteInfo::new()).unwrap();

	let consumer = producer
		.consume()
		.scope("", &scopes(&["alpha", "beta"]))
		.unwrap()
		.covering();
	let mut announced = consumer.routes();
	announced.expect_next_active("").await;
	announced.assert_next_wait();
}

#[kio::test]
async fn scope_takes_prefixes_each_covering_its_subtree() {
	let producer = origin(1).produce();

	// The empty prefix grants everything.
	let root = producer.scope("", &Prefixes::all()).unwrap();
	assert_eq!(root.allowed(), Prefixes::all());

	let scoped = producer.scope("", &scopes(&["room"])).unwrap();
	assert_eq!(scoped.allowed(), scopes(&["room"]));
	assert!(scoped.route("room", RouteOptions::default()).is_ok());
	assert!(scoped.route("room/alice", RouteOptions::default()).is_ok());
	assert!(matches!(
		scoped.route("roomy", RouteOptions::default()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	// Multiple prefixes round-trip, with nested ones collapsed.
	let multi = producer.scope("", &scopes(&["room", "room/chat", "anon"])).unwrap();
	assert_eq!(multi.allowed(), scopes(&["room", "anon"]));

	// The consumer side reports the same way.
	let consumer = producer.consume().scope("", &scopes(&["room"])).unwrap();
	assert_eq!(consumer.allowed(), scopes(&["room"]));

	// A root no prefix can spell is refused, not read as a pattern.
	assert!(matches!(
		producer.scope("room/*", &Prefixes::all()),
		Err(Error::BoundsExceeded(_))
	));
}

#[kio::test]
async fn route_table_prunes_to_empty() {
	let producer = origin(1).produce();
	let consumer = producer.consume();

	// Routes and cursors hang at their prefixes; the nodes on the way exist
	// only while something is there.
	let cursor = consumer
		.scope("", &scopes(&["room/a", "other/deep/head"]))
		.unwrap()
		.routes();
	let route = producer.announce("room/a/b/c", RouteInfo::new()).unwrap();
	{
		let table = producer.shared.lock();
		assert!(
			table
				.routes
				.root
				.find(Path::from_static("room/a/b/c").parts())
				.is_some()
		);
		assert!(
			table
				.routes
				.root
				.find(Path::from_static("other/deep/head").parts())
				.is_some()
		);
		assert_eq!(table.routes.root.cursors_below, 2);
	}

	drop(route);
	drop(cursor);
	let table = producer.shared.lock();
	assert!(table.routes.root.is_empty());
	assert_eq!(table.routes.root.cursors_below, 0);
}

/// A session handed an `origin::Producer` drops it once it has its own
/// handles, so the driver must keep running while a published broadcast
/// lives, and finish once the last one is gone.
#[kio::test]
async fn a_published_broadcast_keeps_the_driver_running() {
	let (producer, mut driver) = Producer::new(Config::from(origin(1)));
	let waiter = kio::Waiter::noop();
	let broadcast = producer.route("room/a", RouteOptions::hidden()).unwrap();
	drop(producer);
	assert!(
		driver.poll(Instant::now(), &waiter).is_ok(),
		"the broadcast is lifecycle work"
	);
	drop(broadcast);
	assert!(matches!(driver.poll(Instant::now(), &waiter), Err(Error::Closed)));
}

/// The task feeding a route node never keeps the driver running: it finishes once
/// the last owner drops, whatever read handles remain, and still feeds the node the
/// withdrawals that last drop queued.
#[kio::test]
async fn a_route_node_never_keeps_the_driver_running() {
	let (producer, mut driver) = Producer::new(Config::from(origin(1)));
	let waiter = kio::Waiter::noop();
	let consumer = producer.consume();
	let alice = producer.announce("room/alice", RouteInfo::new()).unwrap();
	let stream = route_stream(&consumer.route_node());
	assert!(
		driver.poll(Instant::now(), &waiter).is_ok(),
		"the producer owns the origin"
	);
	while stream.try_wire().is_some() {}
	drop(alice);
	drop(producer);
	assert!(matches!(driver.poll(Instant::now(), &waiter), Err(Error::Closed)));
	let changes = route_changes(&stream);
	assert!(
		changes
			.iter()
			.any(|(path, live)| path.as_str() == "room/alice" && !live),
		"the stream is told the withdrawal: {changes:?}"
	);
}

/// A handler holding only its `Route` keeps serving once every producer
/// handle drops, and the driver finishes once the handler is gone too.
#[kio::test]
#[cfg(feature = "async")]
async fn a_dynamic_keeps_the_driver_running() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let run = kio::clock::sim::spawn(crate::clock::run(driver));
	let consumer = producer.consume();
	let server = producer.forward("room", RouteInfo::new()).unwrap();
	drop(producer);

	let pending = consumer.request("room/alice", None);
	let request = queued(&server).await;
	let source = broadcast::Info::new().produce();
	request.serve(&source);
	let resolved = pending.await.expect("the dynamic still serves");

	drop(resolved);
	drop(source);
	drop(server);
	kio::clock::timeout(Duration::from_secs(5), run)
		.await
		.expect("driver must finish once the dynamic is gone")
		.unwrap();
	drop(consumer);
}

/// A reader still on a retracted broadcast's track keeps its front draining, but
/// never keeps the driver from finishing once nothing owns the origin.
#[kio::test]
#[cfg(feature = "async")]
async fn a_retracted_reader_never_holds_the_driver() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let run = kio::clock::sim::spawn(crate::clock::run(driver));
	let consumer = producer.consume();
	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let sub = resolved.track("video").unwrap().subscribe(None).await.unwrap();

	broadcast.withdraw();
	settle(|| resolved.is_closed()).await;
	drop(broadcast);
	drop(producer);
	kio::clock::timeout(Duration::from_secs(5), run)
		.await
		.expect("driver must finish once the producers are gone")
		.unwrap();
	drop(sub);
	drop(track);
}

/// A subscriber that asked before the retraction but was not polled yet still finds
/// the copy after the origin is orphaned and its driver finishes.
#[kio::test]
#[cfg(feature = "async")]
async fn an_orphaned_front_keeps_the_copy_for_a_pending_subscriber() {
	let (producer, driver) = Producer::new(Config::from(origin(1)));
	let run = kio::clock::sim::spawn(crate::clock::run(driver));
	let consumer = producer.consume();
	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let mut track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let sub = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let pending = resolved.track("video").unwrap().subscribe(None);

	broadcast.withdraw();
	settle(|| resolved.is_closed()).await;
	drop(broadcast);
	drop(producer);
	kio::clock::timeout(Duration::from_secs(5), run)
		.await
		.expect("driver must finish once the producers are gone")
		.unwrap();
	track
		.write_frame(Frame::new(crate::Timestamp::ZERO, b"late".as_ref()))
		.unwrap();
	let mut late = pending.await.expect("subscribes");
	let mut group = late.recv_group().await.expect("recv").expect("the source's group");
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"late");
	drop(sub);
}

/// A track whose last reader leaves as its broadcast ends, before the front parks it,
/// lets go of its copy: the source is not kept subscribed for nobody.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_unread_as_its_broadcast_ends_releases_its_source() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	let broadcast = producer.route("room/alice", RouteOptions::default()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let resolved = consumer.request("room/alice", None).await.expect("resolves");
	let sub = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	kio::clock::timeout(Duration::from_secs(1), track.demand().until(|wanted| wanted))
		.await
		.expect("the front subscribed the source")
		.unwrap();

	// The front looks at a closed source before demand edges, so it ends with the
	// track unread and its copy not parked yet.
	drop(sub);
	drop(broadcast);
	settle(|| resolved.is_closed()).await;

	kio::clock::timeout(Duration::from_secs(5), track.demand().until(|wanted| !wanted))
		.await
		.expect("the ended copy must not keep the source subscribed")
		.unwrap();
}

#[kio::test]
async fn source_selection_leases_survive_reprices_but_never_revive_pending_work() {
	let producer = origin(1).produce();
	let broad = producer.forward("room", RouteInfo::new().with_via(origin(2))).unwrap();
	let selected = broad.request_validity(&Path::from_static("room/a")).unwrap();
	let pending = selected.current();
	assert!(!pending.is_closed());
	broad.update(broad.route().unwrap().with_cost(Cost::from(7))).unwrap();
	assert!(!pending.is_closed());
	// Another peer's winning route cannot change what a request on peer 2 names.
	let other = producer
		.forward("room/a", RouteInfo::new().with_via(origin(3)))
		.unwrap();
	assert!(!pending.is_closed());
	let replacement = producer
		.forward("room/a", RouteInfo::new().with_via(origin(2)))
		.unwrap();
	assert!(pending.is_closed());
	assert!(selected.current().is_closed());
	// No waiter has polled between these changes: the old lease must still be dead.
	drop(replacement);
	let fresh = selected.current();
	assert!(!fresh.is_closed());
	assert!(pending.is_closed());
	drop(other);
	assert!(!fresh.is_closed());
	drop(broad);
	assert!(fresh.is_closed());
}

/// The answering lease outlives a withdrawal, since the peer still answers for the
/// identity it retracted, and ends once another identity takes the path.
#[kio::test]
async fn source_selection_answering_ends_only_on_a_replacement() {
	let producer = origin(1).produce();
	let path = Path::from_static("room/a");
	let first = producer.forward("room", RouteInfo::new().with_via(origin(2))).unwrap();
	let selected = first.request_validity(&path).unwrap();
	let answering = selected.answering();
	// A route that loses to the selected one replaces nothing.
	let worse = producer
		.forward("room", RouteInfo::new().with_via(origin(2)).with_cost(Cost::from(7)))
		.unwrap();
	assert!(!answering.is_closed());
	drop(worse);

	let replacement = producer
		.forward("room/a", RouteInfo::new().with_via(origin(2)))
		.unwrap();
	assert!(answering.is_closed());
	// Winning again opens a new lease, which a withdrawal leaves open.
	drop(replacement);
	let answering = selected.answering();
	assert!(!answering.is_closed());
	drop(first);
	assert!(selected.current().is_closed());
	assert!(!answering.is_closed());

	// Announced again, the path has a new identity: a replacement.
	let _again = producer.forward("room", RouteInfo::new().with_via(origin(2))).unwrap();
	assert!(answering.is_closed());
}

#[kio::test]
async fn source_selection_unregisters_without_retaining_the_source() {
	let producer = origin(1).produce();
	let route = producer.forward("room", RouteInfo::new().with_via(origin(2))).unwrap();
	let path = Path::from_static("room/a");
	let selected = route.request_validity(&path).unwrap();
	let lease = selected.current();
	drop(selected);
	assert!(lease.is_closed());
	let table = producer.shared.lock();
	assert_eq!(table.routes.root.watches_below, 0);
}

#[kio::test]
async fn watch_wakes_only_for_covering_changes() {
	let producer = origin(1).produce();
	let waiter = kio::Waiter::noop();
	let watch = producer
		.shared
		.lock()
		.watch(&producer.shared, &Path::from_static("room/a"));
	let seen = watch.seen();

	// A route beside the path or beneath it covers nothing at the path.
	let _other = producer.announce("other", RouteInfo::new()).unwrap();
	let _below = producer.announce("room/a/b", RouteInfo::new()).unwrap();
	assert!(watch.poll_changed(&waiter, seen).is_pending());

	// A route above it does, and so does its retraction.
	let above = producer.announce("room", RouteInfo::new()).unwrap();
	assert!(watch.poll_changed(&waiter, seen).is_ready());
	let seen = watch.seen();
	drop(above);
	assert!(watch.poll_changed(&waiter, seen).is_ready());
	let seen = watch.seen();

	// A local broadcast attaching at the exact path does; one beside it does not.
	let _beside = producer.route("room/b", RouteOptions::hidden()).unwrap();
	assert!(watch.poll_changed(&waiter, seen).is_pending());
	let _here = producer.route("room/a", RouteOptions::hidden()).unwrap();
	assert!(watch.poll_changed(&waiter, seen).is_ready());

	// Dropping the watch takes it out of the table.
	drop(watch);
	let table = producer.shared.lock();
	let node = table
		.routes
		.root
		.find(Path::from_static("room/a").parts())
		.expect("route below keeps the node");
	assert!(node.watches.is_empty());
	assert_eq!(table.routes.root.watches_below, 0);
}

#[kio::test]
async fn a_discarded_front_task_unregisters_its_watch() {
	let (producer, _driver) = Producer::new(Config::from(origin(1)));
	let consumer = producer.consume();
	let _served = producer.forward("room", RouteInfo::new()).unwrap();
	// A consumer outlives its producer by design, so the task set can refuse
	// submissions while the origin is still open. The front's task is then
	// dropped on the spot, taking its `Watch` with it: the request must not
	// still be holding the table lock the watch unregisters under.
	drop(producer);
	let _pending = consumer.request("room/a", None);
}

#[kio::test]
async fn published_names_refuse_navigation_segments() {
	let producer = origin(1).produce();
	for path in ["room/./cam", "room/../cam", ".", ".."] {
		assert!(producer.route(path, RouteOptions::hidden()).is_err(), "created {path}");
		assert!(producer.announce(path, RouteInfo::new()).is_err(), "announced {path}");
	}
	let scoped = producer.scope("room/..", &Prefixes::all()).unwrap();
	assert!(scoped.route("cam", RouteOptions::hidden()).is_err());
	for path in ["room/.pro/cam", "room/a..b", "room/cam"] {
		let _route = producer.route(path, RouteOptions::hidden()).unwrap();
	}
}

#[kio::test]
async fn published_names_refuse_control_characters() {
	let producer = origin(1).produce();
	for char in ['\0', '\n', '\u{1f}', '\u{7f}', '\u{80}', '\u{9f}'] {
		let path = format!("room/a{char}b");
		assert!(matches!(
			producer.route(path.as_str(), RouteOptions::hidden()),
			Err(Error::Path(path::Error::ControlChar))
		));
		assert!(matches!(
			producer.announce(path.as_str(), RouteInfo::new()),
			Err(Error::Path(path::Error::ControlChar))
		));
	}
	// The characters on either side of each control range, and a format character.
	for char in [' ', '~', '\u{a0}', '\u{200b}'] {
		let _route = (producer.route(format!("room/a{char}b").as_str(), RouteOptions::hidden())).unwrap();
	}
}

/// A handler answers a request by publishing at its path, so one naming a path nothing can be
/// published at would make its answer fail.
#[kio::test]
async fn an_unpublishable_request_never_reaches_a_claim() {
	let producer = origin(1).produce();
	let claim = producer.forward("pool", RouteInfo::new()).unwrap();
	let consumer = producer.consume();
	let waiter = kio::Waiter::noop();
	for path in ["pool/a\nb", "pool/../b", "pool/*"] {
		let lookup = consumer.lookup(Path::new(path).unwrap(), None).into_inner();
		assert!(
			matches!(
				lookup.poll_ok(&waiter),
				Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)))
			),
			"{path:?}"
		);
	}
	assert!(claim.poll_requested(&waiter).is_pending());
}

/// A `*` names no prefix, so no broadcast, claim, mount point, or lookup may hold one.
#[kio::test]
async fn a_star_is_refused_everywhere_a_path_is_named() {
	let producer = origin(1).produce();
	let consumer = producer.consume();
	for path in ["room/*", "room/cam*1", "**"] {
		assert!(matches!(
			producer.route(path, RouteOptions::default()),
			Err(Error::Path(path::Error::Wildcard))
		));
		assert!(matches!(
			producer.announce(path, RouteInfo::new()),
			Err(Error::Path(path::Error::Wildcard))
		));
		assert!(matches!(
			producer.mount(path, "room"),
			Err(Error::Path(path::Error::Wildcard))
		));
		assert!(matches!(
			consumer.follow(path, None),
			Err(Error::Path(path::Error::Wildcard))
		));
	}
}

/// A lookup whose rooted path exceeds the wire's depth is refused before it registers an
/// interest no session could encode.
#[kio::test]
async fn a_lookup_past_the_depth_limit_is_refused() {
	let producer = origin(1).produce();
	let half = vec!["a"; Path::MAX_PARTS / 2 + 1].join("/");
	let rooted = producer.consume().scope(half.as_str(), &Prefixes::all()).unwrap();
	assert!(matches!(
		rooted.follow(half.as_str(), None),
		Err(Error::BoundsExceeded(_))
	));
}

#[kio::test]
async fn scope_empty_union_grants_nothing() {
	let producer = origin(1).produce();

	// An empty set grants nothing: scoping is refused, like a disjoint prefix.
	assert!(matches!(
		producer.scope("", &Prefixes::new()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		producer.consume().scope("", &Prefixes::new()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
}

#[kio::test]
async fn scope_nests_and_rebases_roots() {
	let producer = origin(1).produce();

	// Narrowing twice intersects; the grant stays in the new vocabulary.
	let scoped = producer.scope("", &scopes(&["room"])).unwrap();
	let nested = scoped.scope("", &scopes(&["room/chat"])).unwrap();
	assert_eq!(nested.allowed(), scopes(&["room/chat"]));

	// A disjoint nesting is refused, not widened.
	assert!(matches!(
		scoped.scope("", &scopes(&["other"])),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	// A literal root rebases the grant without changing its meaning.
	let rooted = nested.scope("room/chat", &Prefixes::all()).unwrap();
	assert_eq!(rooted.allowed(), scopes(&[""]));

	// Publishing through the nested view lands where the root says.
	let broadcast = nested.route("room/chat/live", RouteOptions::hidden()).unwrap();
	assert!(producer.consume().get_broadcast("room/chat/live").is_some());
	broadcast.broadcast().close();
}

#[kio::test]
async fn scope_intersects_and_rebases_prefixes() {
	let producer = origin(1).produce();
	// Narrowing keeps the deeper of two nested prefixes, whichever side holds it.
	let rooms = producer.scope("", &scopes(&["room", "lobby/a"])).unwrap();
	let both = rooms.scope("", &scopes(&["room/chat", "lobby"])).unwrap();
	assert_eq!(both.allowed(), scopes(&["room/chat", "lobby/a"]));

	let alice = producer.scope("", &scopes(&["room/alice"])).unwrap();
	let rooted = alice.scope("room", &Prefixes::all()).unwrap();
	assert_eq!(rooted.allowed(), scopes(&["alice"]));
	assert!(matches!(
		alice.scope("room/bob", &Prefixes::all()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	// A prefix covers its whole subtree, so what lies beneath publishes too.
	let broadcast = alice.route("room/alice", RouteOptions::hidden()).unwrap();
	let cam = alice.route("room/alice/cam", RouteOptions::hidden()).unwrap();
	assert!(matches!(
		alice.route("room/bob", RouteOptions::hidden()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(producer.consume().get_broadcast("room/alice").is_some());
	drop((broadcast, cam));
}

#[kio::test]
async fn announced_lists_full_names_in_replay_and_live_changes() {
	let producer = origin(1).produce();
	let consumer = producer.consume().scope("project", &Prefixes::all()).unwrap();
	let cam = producer.announce("project/cam.hang", RouteInfo::new()).unwrap();
	let chat = producer.announce("project/lobby.chat", RouteInfo::new()).unwrap();
	let _other = producer.announce("elsewhere/lobby.chat", RouteInfo::new()).unwrap();
	let mut selected = consumer.routes();
	selected.expect_next_active("cam.hang").await;
	selected.expect_next_active("lobby.chat").await;
	selected.assert_next_wait();

	let nested = producer.announce("project/room/lobby.chat", RouteInfo::new()).unwrap();
	selected.expect_next_active("room/lobby.chat").await;
	drop(nested);
	selected.expect_next_ended("room/lobby.chat").await;
	drop(cam);
	drop(chat);
}

#[kio::test]
async fn announced_keeps_lifecycle_and_filters_before_rerooting() {
	let producer = origin(1).produce();
	let consumer = producer.consume().scope("room/alice", &Prefixes::all()).unwrap();
	let broad = producer.announce("room", RouteInfo::new()).unwrap();
	let mut selected = consumer.routes();
	selected.assert_next_wait();

	let first_identity = crate::Identity::random();
	let exact = producer
		.announce("room/alice", RouteInfo::new().with_identity(first_identity.clone(), 0))
		.unwrap();
	assert!(
		matches!(selected.expect_next().await, RouteEvent { kind: RouteKind::Start, announce: a } if a.prefix.is_empty())
	);
	exact
		.update(RouteInfo::new().with_identity(first_identity, 0).with_cost(2))
		.unwrap();
	assert!(
		matches!(selected.expect_next().await, RouteEvent { kind: RouteKind::Update, announce: a } if a.route.cost == Cost::new(2))
	);
	exact
		.update(RouteInfo::new().with_identity(crate::Identity::random(), 0))
		.unwrap();
	assert!(matches!(
		selected.expect_next().await,
		RouteEvent {
			kind: RouteKind::Restart,
			..
		}
	));
	drop(exact);
	selected.expect_next_ended("").await;
	selected.assert_next_wait();
	let _again = producer.announce("room/alice", RouteInfo::new()).unwrap();
	assert!(matches!(
		selected.expect_next().await,
		RouteEvent {
			kind: RouteKind::Start,
			..
		}
	));
	drop(broad);
	selected.assert_next_wait();
	drop(selected);
	let table = producer.shared.lock();
	assert!(table.cursors.is_empty());
	assert!(table.routes.interests_from(&Path::empty()).is_empty());
}

#[kio::test]
async fn announced_matches_mounted_names_and_keeps_exclusions() {
	let producer = origin(1).produce();
	let _broad = producer.announce(".svc", RouteInfo::new()).unwrap();
	let _hidden = producer
		.announce(".svc/p1/.private/lobby.chat", RouteInfo::new())
		.unwrap();
	let _excluded = producer
		.announce(".svc/p1/private/lobby.chat", RouteInfo::new())
		.unwrap();
	let project = mounted(&producer, "p1", &[""])
		.with_hidden(true)
		.exclude(".svc/private")
		.unwrap();
	let mut selected = project.routes();
	selected.expect_next_active(".svc/.private/lobby.chat").await;
	selected.assert_next_wait();
	let mut inside = project.scope(".svc", &Prefixes::all()).unwrap().routes();
	inside.expect_next_active(".private/lobby.chat").await;
	inside.assert_next_wait();
	let live = producer.announce(".svc/p1/lobby.chat", RouteInfo::new()).unwrap();
	selected.expect_next_active(".svc/lobby.chat").await;
	inside.expect_next_active("lobby.chat").await;
	drop(live);
	selected.expect_next_ended(".svc/lobby.chat").await;
	inside.expect_next_ended("lobby.chat").await;
}

#[kio::test]
#[cfg(feature = "async")]
async fn announced_requests_covering_routes_and_preserves_shared_fronts_and_stats() {
	let registry = stats::Registry::new(stats::Config::new());
	let producer = origin(1).produce();
	let local = producer.route("project/cam.chat", RouteOptions::default()).unwrap();
	let overlap = producer.forward("project/room", RouteInfo::new()).unwrap();
	// Scoped to two paths beneath `project`, so the route at `project/room` covers one of
	// them without being listed.
	let consumer = (producer.consume())
		.scope("project", &scopes(&["cam.chat", "room/lobby.chat"]))
		.unwrap()
		.local()
		.with_stats(
			registry
				.tier(stats::Tier::default())
				.session(crate::stats::SessionInfo::new(Path::from_static("project"))),
		);
	let mut selected = consumer.routes();
	selected.expect_next_active("cam.chat").await;
	selected.assert_next_wait();
	let resolved = consumer.request("cam.chat", None).await.unwrap();
	let original = producer
		.consume()
		.local()
		.request("project/cam.chat", None)
		.await
		.unwrap();
	assert!(
		resolved.is_clone(&original),
		"the view shares the origin's existing front"
	);
	let track = local
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	let mut written = track.append_next().unwrap();
	written
		.write_frame(Frame::new(written.key_time(), b"frame".as_ref()))
		.unwrap();
	written.finish().unwrap();
	let _track = track.finish().unwrap();
	let mut reader = resolved.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = reader.recv_group().await.unwrap().unwrap();
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"frame");
	let mut report = stats::Report::default();
	registry.report(&mut report, crate::clock::Instant::now());
	assert_eq!(report.traffic.len(), 1);
	assert_eq!(report.traffic[0].path.as_str(), "project/cam.chat");
	assert_eq!(report.traffic[0].publisher.announces_started, 1);
	assert_eq!(report.traffic[0].publisher.bytes, 5);
	drop(selected);
	registry.report(&mut report, crate::clock::Instant::now());
	assert_eq!(report.traffic[0].publisher.announces_ended, 1);

	// Discovery of a request still sees a covering route that enumeration omits.
	let mut routes = consumer.path_routes("room/lobby.chat").unwrap();
	assert!(routes.next().await.is_some());
	drop(routes);
	drop(overlap);
	let source = producer.claim("project/room", RouteOptions::default()).unwrap();
	let pending = consumer.request("room/lobby.chat", None);
	let request = source.requested().await.unwrap();
	request.serve(local.broadcast().consume());
	pending.await.unwrap();
}

#[kio::test]
async fn local_broadcast_wins_announcement_ties() {
	let producer = origin(1).produce();
	let remote = producer.announce("room/alice", RouteInfo::new().with_cost(9)).unwrap();
	let local = producer.route("room/alice", RouteOptions::hidden()).unwrap();
	local.announce().unwrap();

	let mut announced = producer.consume().routes();
	let Some(RouteEvent {
		kind: RouteKind::Start,
		announce: update,
	}) = announced.try_next()
	else {
		panic!("expected one winning route");
	};
	assert_eq!(update.prefix.as_str(), "room/alice");
	assert_eq!(update.route.cost, Cost::default());
	announced.assert_next_wait();

	drop(local);
	drop(remote);
}

/// Charging a link accumulates onto the static price, saturating rather than wrapping
/// so a bogus peer sorts last, not first. The ceiling is the largest cost a
/// varint can carry, so whatever a peer advertises, the sum we forward still
/// encodes.
#[kio::test]
async fn cost_charge_saturates() {
	assert_eq!(Cost::new(4).charged(5), Cost::new(9));
	assert_eq!(Cost::new(u64::MAX).charged(10), Cost::new(MAX_COST));

	assert_eq!(Cost::UNKNOWN.charged(3), Cost::new(3));
}

/// Mint an origin whose pool reclaims idle content after `expiry`.
#[cfg(feature = "async")]
fn expiring_origin(expiry: Duration) -> Producer {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(expiry));
	Config {
		pool,
		..Config::default()
	}
	.produce()
}

/// A publisher that stalls with a group still open runs no write path, so the
/// track's own write-driven expiry never fires and a reader parked in that group
/// is never told. The driver's wall-clock sweep is the bound.
#[kio::test]
#[cfg(feature = "async")]
async fn stalled_publisher_open_group_is_reclaimed() {
	let expiry = Duration::from_secs(1);
	let origin = expiring_origin(expiry);
	let broadcast = origin.route("test", RouteOptions::hidden()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();

	let mut stalled = track.append_next().unwrap();
	stalled
		.write_frame(Frame::new(stalled.key_time(), b"x".as_slice()))
		.unwrap();
	// A successor, so the stalled group is not the protected live edge. Its
	// timestamp is inside the max age, so the stalled group stays fresh and
	// subscription expiry never skips it: only reclamation can bound it.
	let _successor = track.append_next().unwrap();

	let mut reading = stalled.consume();
	assert!(reading.read_frame().await.unwrap().is_some());

	// Production goes quiet: nothing writes to this track again. Bounded so a
	// regression fails rather than parking forever, which is the bug itself. Time
	// is simulated, so the wait costs nothing.
	let reclaimed = kio::clock::timeout(Duration::from_secs(60), reading.read_frame()).await;
	assert!(
		matches!(reclaimed, Ok(Err(Error::Stream(crate::StreamError::Evicted)))),
		"the sweep must reclaim an idle open group and surface the gap, got {reclaimed:?}"
	);
}

/// Reclamation is the pool's policy, not the origin's: a pool with no expiry
/// window keeps idle content until byte pressure takes it, sweep or no sweep.
#[kio::test]
#[cfg(feature = "async")]
async fn sweep_respects_a_disabled_expiry() {
	let origin = Config {
		pool: cache::Pool::unbounded(),
		..Config::default()
	}
	.produce();
	let broadcast = origin.route("test", RouteOptions::hidden()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();

	let mut stalled = track.append_next().unwrap();
	stalled
		.write_frame(Frame::new(stalled.key_time(), b"x".as_slice()))
		.unwrap();
	let _successor = track.append_next().unwrap();

	let mut reading = stalled.consume();
	assert!(reading.read_frame().await.unwrap().is_some());

	kio::clock::sim::advance(Duration::from_secs(3600)).await;

	assert!(
		reading.read_frame().now_or_never().is_none(),
		"a pool without an expiry window never reclaims"
	);
}

/// A route at `prefix` for [`indexed_ranking_matches_a_full_sort`], its ranking fields from
/// `seed`.
fn ranked_entry(prefix: &Path, id: u64, seed: [u8; 8]) -> RouteEntry {
	RouteEntry {
		id,
		since: id,
		// A few identities, so routes share them and supersede or stand by for each other.
		identity: format!("identity-{}", seed[0] % 3).parse().expect("a valid identity"),
		epoch: u64::from(seed[1] % 3),
		prefix: prefix.clone(),
		below: 0,
		unserved: Arc::from([]),
		hidden: Arc::from([]),
		exact: Exact::default(),
		alone: false,
		hops: Hops::new(),
		cost: Cost::new(u64::from(seed[2] % 3)),
		auth: None,
		priority: Priority::new(0),
		via: Hop::UNKNOWN,
		peer_node: None,
		#[cfg(feature = "_relay")]
		registration: None,
		local: false,
		link: Link::Peer,
		marked: false,
		node: (!seed[3].is_multiple_of(3)).then_some(crate::route::NodeName {
			relay: crate::NodeId::new(1 + u64::from(seed[3] % 2)).unwrap(),
			marked: false,
		}),
		lane: Lane {
			primary: seed[4].is_multiple_of(2),
			turn: u64::from(seed[4] / 4 % 3),
			exported: (seed[4] / 2).is_multiple_of(2),
			priority: None,
			above: seed[5] % 3,
			lifecycle: u64::from(seed[5] / 3 % 2),
		},
		draining: seed[6].is_multiple_of(4),
		available: !seed[6].is_multiple_of(5),
		server: None,
		job: None,
		source: None,
		advertised: !seed[7].is_multiple_of(7),
		stale: seed[7].is_multiple_of(11),
		retired: seed[7].is_multiple_of(13),
	}
}

/// The best route a cursor presenting `prefix` sees among `entries`, as ranked before the
/// table indexed them: every route sorted, then the epochs and closest ways of the visible ones.
fn sorted_best(prefix: &Path, entries: &Entries, visible: impl Fn(&RouteEntry) -> bool) -> Option<u64> {
	let mut sorted: Vec<_> = (entries.iter())
		.map(|entry| {
			(
				(entry.lane.above, !entry.serves(prefix), route_order(prefix, entry)),
				entry,
			)
		})
		.collect();
	sorted.sort_unstable_by_key(|(order, _)| *order);
	let visible = (sorted.iter().map(|(_, entry)| *entry)).filter(|entry| entry.live() && visible(entry));
	let epochs = Epochs::of(visible.clone());
	let mut eligible = visible.filter(|entry| !epochs.superseded(entry));
	let closest = Closest::of(eligible.clone());
	eligible.find(|entry| !closest.standby(entry)).map(|entry| entry.id)
}

proptest::proptest! {
	/// The ranking a prefix's routes keep as they arrive, change, and leave picks what sorting
	/// them all would, for any cursor.
	#[test]
	fn indexed_ranking_matches_a_full_sort(
		seeds in proptest::collection::vec(proptest::array::uniform8(proptest::prelude::any::<u8>()), 1..24),
		edits in proptest::collection::vec((proptest::prelude::any::<u8>(), proptest::array::uniform8(proptest::prelude::any::<u8>())), 0..24),
		hide in 0u64..4,
	) {
		let prefix = Path::from_static("a/b");
		let mut entries = Entries::default();
		for (id, seed) in seeds.iter().enumerate() {
			entries.insert(ranked_entry(&prefix, id as u64, *seed));
		}
		// A cursor that sees every route, and one that hides some, as a split horizon does.
		let visible = |entry: &RouteEntry| entry.live() && (hide == 0 || entry.id % 4 != hide);
		proptest::prop_assert_eq!(entries.best(false, visible).map(|entry| entry.id), sorted_best(&prefix, &entries, visible));
		for (pick, seed) in edits {
			let ids: Vec<u64> = entries.iter().map(|entry| entry.id).collect();
			let Some(&id) = ids.get(usize::from(pick) % ids.len().max(1)) else {
				break;
			};
			match pick % 3 {
				0 => {
					entries.remove(id);
				}
				_ => {
					entries.edit(id, |entry| *entry = ranked_entry(&prefix, id, seed));
				}
			}
			proptest::prop_assert_eq!(entries.best(false, visible).map(|entry| entry.id), sorted_best(&prefix, &entries, visible));
			// The indexes hold exactly what the routes do.
			let live = entries.iter().filter(|entry| entry.live()).count();
			proptest::prop_assert_eq!(entries.ranked.len(), live);
			let identified: usize = entries.identities.values().map(|identified| identified.ids.len()).sum();
			proptest::prop_assert_eq!(identified, entries.iter().count());
			for (identity, identified) in &entries.identities {
				let newest = entries.of(identity).map(|entry| entry.epoch).max();
				proptest::prop_assert_eq!(Some(identified.newest), newest);
				let at_newest = entries.of(identity).filter(|entry| Some(entry.epoch) == newest).count();
				proptest::prop_assert_eq!(identified.at_newest, at_newest);
			}
			let legacy_peer = entries
				.iter()
				.filter(|entry| entry.node.is_none() && entry.link != Link::Local && entry.link != Link::Upstream)
				.count();
			let legacy_upstream = entries
				.iter()
				.filter(|entry| entry.node.is_none() && entry.link == Link::Upstream)
				.count();
			proptest::prop_assert_eq!(entries.legacy_peer, legacy_peer);
			proptest::prop_assert_eq!(entries.legacy_upstream, legacy_upstream);
			let own_live = entries.iter().filter(|entry| entry.live() && entry.node.is_none()).count();
			proptest::prop_assert_eq!(entries.own_ranked.len(), own_live);
			let own_visible = |entry: &RouteEntry| entry.node.is_none() && visible(entry);
			proptest::prop_assert_eq!(
				entries.best(true, own_visible).map(|entry| entry.id),
				sorted_best(&prefix, &entries, own_visible)
			);
			for entry in entries.iter() {
				let oracle = entries.iter().any(|other| dominated_by(entry, other));
				proptest::prop_assert_eq!(entries.dominated(entry), oracle);
			}
		}
	}

	/// Indexed `Dominators` matches the full-scan `dominated_by` oracle across every
	/// combination of link, marked, primary, exported, priority, cost, above, minted/real
	/// identity, and hop chains, through inserts, in-place edits, and removals, and `dominance_affected_by`
	/// never misses a dominance flip on insert/remove.
	#[test]
	fn indexed_dominators_match_full_scan(
		ops in proptest::collection::vec(
			(proptest::prelude::any::<u8>(), proptest::array::uniform8(proptest::prelude::any::<u8>())),
			1..48,
		),
	) {
		let prefix = Path::from_static("a/b/c");
		let make_entry = |id: u64, seed: [u8; 8]| -> RouteEntry {
			let minted = seed[0].is_multiple_of(2);
			let identity = match minted {
				true => crate::identity::decoded(&format!("minted-{}", seed[0] % 4), true).unwrap(),
				false => crate::identity::decoded(&format!("real-{}", seed[0] % 3), false).unwrap(),
			};
			let link = match seed[1] % 3 {
				0 => Link::Local,
				1 => Link::Peer,
				_ => Link::Upstream,
			};
			let node = seed[2].is_multiple_of(2).then_some(crate::route::NodeName {
				relay: crate::NodeId::new(u64::from(seed[2] / 2 % 3) + 10).unwrap(),
				marked: seed[1].is_multiple_of(2),
			});
			let mut chain = Vec::new();
			if seed[3].is_multiple_of(3) {
				chain.push(Hop::UNKNOWN);
			}
			for k in 0..(seed[3] / 3 % 3) {
				chain.push(Hop::new(u64::from(seed[4] % 3) + 1 + u64::from(k)).unwrap());
			}
			if let Some(n) = node {
				chain.push(Hop::from(n.relay));
			}
			let mut hops = Hops::new();
			for hop in chain {
				let _ = hops.push(hop);
			}
			RouteEntry {
				id,
				since: id,
				identity,
				epoch: 0,
				prefix: prefix.clone(),
				below: 0,
				unserved: match seed[4] / 3 % 4 {
					0 => Arc::from([Path::from_static("a/b/c/private")]),
					1 => Arc::from([Path::from_static(".stats")]),
					_ => Arc::from([]),
				},
				hidden: match seed[4] / 12 % 4 {
					0 => Arc::from([Path::from_static("a/b")]),
					1 => Arc::from([Path::from_static("other")]),
					_ => Arc::from([]),
				},
				exact: match seed[4] / 48 % 3 {
					0 => Exact::Only(Arc::from([Path::from_static("a/b")])),
					_ => Exact::default(),
				},
				alone: false,
				hops,
				cost: Cost::new(u64::from(seed[5] % 4)),
				auth: None,
				priority: Priority::new((seed[6] % 5) as i8 - 2),
				via: Hop::UNKNOWN,
				peer_node: None,
				#[cfg(feature = "_relay")]
				registration: None,
				local: link == Link::Local,
				link,
				marked: (seed[6] / 5).is_multiple_of(2),
				node,
				lane: Lane {
					primary: !(seed[5] / 4).is_multiple_of(3),
					turn: u64::from(seed[6] / 10 % 3),
					exported: !(seed[5] / 12).is_multiple_of(3),
					priority: None,
					above: seed[7] % 4,
					lifecycle: 0,
				},
				draining: false,
				available: !(seed[7] / 4).is_multiple_of(3),
				server: None,
				job: None,
				source: None,
				advertised: !(seed[7] / 12).is_multiple_of(5),
				stale: false,
				retired: false,
			}
		};

		let mut entries = Entries::default();
		let mut next_id = 1u64;
		for (op, seed) in ops {
			let before: Vec<(u64, bool)> = entries
				.iter()
				.map(|e| (e.id, entries.dominated(e)))
				.collect();
			let ids: Vec<u64> = entries.iter().map(|e| e.id).collect();
			let removed;
			let changed: Option<(&RouteEntry, bool)> = if !ids.is_empty() && op % 4 == 0 {
				let target = ids[usize::from(op) % ids.len()];
				removed = entries.remove(target);
				removed.as_ref().map(|entry| (entry, false))
			} else if !ids.is_empty() && op % 4 == 1 {
				// An update rewrites a route in place, flipping its lane among the rest; every
				// cursor at the prefix resyncs after one, so only the index is checked.
				let target = ids[usize::from(op) % ids.len()];
				entries.edit(target, |entry| *entry = make_entry(target, seed));
				None
			} else {
				let id = next_id;
				next_id += 1;
				let entry = make_entry(id, seed);
				entries.insert(entry);
				entries.get(id).map(|entry| (entry, true))
			};

			// Every entry's indexed `dominated` matches the full-scan oracle.
			for entry in entries.iter() {
				let oracle = entries.iter().any(|other| dominated_by(entry, other));
				proptest::prop_assert_eq!(entries.dominated(entry), oracle);
			}
			// If any existing entry's dominance flipped due to a lite-07 insert/remove,
			// `dominance_affected_by` must report true.
			if let Some((changed_entry, added)) = changed
				&& changed_entry.node.is_some()
			{
				let flipped = before
					.iter()
					.any(|(id, was)| entries.get(*id).is_some_and(|e| entries.dominated(e) != *was));
				if flipped {
					proptest::prop_assert!(entries.dominance_affected_by(changed_entry, added));
				}
			}
		}
	}
}

/// Dominance suppression in `NodeFilter::Own` enforces all safety guards:
/// local clients are never suppressed; broader lite-07 claims never suppress narrower routes;
/// marked or `Link::Upstream` lite-07 routes never suppress unmarked `Link::Peer` routes;
/// independent minted origins with different first non-anonymous hops never suppress each
/// other; chains starting with an anonymous hop match on first non-anonymous hop; and
/// domination withdraws with `RouteKind::Offline` (`Change::Lost`), staying suppressed while
/// `draining && available` and unsuppressing immediately at 0 ms when `!available`.
#[kio::test]
async fn own_cursor_dominance_guards_and_offline_withdrawal() {
	let producer = origin(99).produce();
	let mut own = producer.consume().with_node(NodeFilter::Own).routes();

	let hops_of = hops;
	let node = node_id;
	let peer_handle = producer.clone().with_link(Link::Peer).with_priority(Priority::new(-1));
	let upstream_handle = producer
		.clone()
		.with_link(Link::Upstream)
		.with_priority(Priority::new(-1));
	let lite07_peer = producer.clone().with_link(Link::Peer).with_priority(Priority::new(0));
	let lite07_upstream = producer
		.clone()
		.with_link(Link::Upstream)
		.with_priority(Priority::new(0));

	// 1. Link::Local lite-06 client is never suppressed by a lite-07 route.
	let local_id = crate::identity::minted();
	let _local = producer
		.announce(
			"local",
			RouteInfo::new()
				.with_identity(local_id.clone(), 0)
				.with_hops(hops_of(&[10]))
				.with_cost(10),
		)
		.unwrap();
	own.expect_next_active("local").await;
	let _l7_local = lite07_peer
		.announce(
			"local",
			RouteInfo::new()
				.with_identity(Identity::random(), 0)
				.with_node(Some(node(2)))
				.with_cost(1),
		)
		.unwrap();
	own.assert_next_wait();

	// 2. Broader lite-07 claim (lane.above > 0) never suppresses narrower lite-06 route.
	let narrow_id = crate::identity::minted();
	let _narrow = peer_handle
		.announce(
			"room/alice",
			RouteInfo::new()
				.with_identity(narrow_id, 0)
				.with_hops(hops_of(&[10]))
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("room/alice").await;
	let _broad = lite07_peer
		.announce(
			"room/alice",
			RouteInfo::new()
				.with_identity(Identity::random(), 0)
				.with_node(Some(node(2)))
				.with_lane(Lane {
					primary: true,
					above: 1,
					..Lane::default()
				})
				.with_cost(1),
		)
		.unwrap();
	own.assert_next_wait();

	// 3. Marked or Link::Upstream lite-07 routes never suppress an unmarked Link::Peer route,
	//    while an unmarked Link::Peer lite-07 route does (and suppresses with RouteKind::Offline).
	let peer_id = crate::identity::minted();
	let _peer_legacy = peer_handle
		.announce(
			"vis",
			RouteInfo::new()
				.with_identity(peer_id.clone(), 0)
				.with_hops(hops_of(&[10]))
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("vis").await;
	let _marked_l7 = lite07_peer
		.announce(
			"vis",
			RouteInfo::new()
				.with_identity(Identity::random(), 0)
				.with_node(Some(node(2)))
				.with_marked(true)
				.with_cost(1),
		)
		.unwrap();
	let _direct_upstream_l7 = lite07_upstream
		.announce(
			"vis",
			RouteInfo::new()
				.with_identity(Identity::random(), 0)
				.with_node(Some(node(3)))
				.with_marked(false)
				.with_cost(1),
		)
		.unwrap();
	own.assert_next_wait();

	// A Link::Upstream lite-06 route IS suppressed by a direct Link::Upstream lite-07 route.
	let _up_legacy = upstream_handle
		.announce(
			"vis",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[10]))
				.with_cost(1),
		)
		.unwrap();
	own.assert_next_wait();

	// Unmarked lite-07 route dominates `peer_legacy`, withdrawing it as Offline (Change::Lost),
	// staying suppressed while draining && available, and unsuppressing at 0 ms when !available.
	let unmarked_l7_id = Identity::random();
	let unmarked_l7 = lite07_peer
		.announce(
			"vis",
			RouteInfo::new()
				.with_identity(unmarked_l7_id.clone(), 0)
				.with_node(Some(node(4)))
				.with_cost(1),
		)
		.unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.as_str() == "vis" && announce.route.identity == Some(peer_id.clone())
	));
	// Draining while still available keeps E suppressed.
	unmarked_l7
		.update(
			RouteInfo::new()
				.with_identity(unmarked_l7_id.clone(), 0)
				.with_node(Some(node(4)))
				.with_draining(true)
				.with_available(true)
				.with_cost(1),
		)
		.unwrap();
	own.assert_next_wait();
	// Going unavailable unsuppresses E immediately at 0 ms.
	let before = kio::clock::now();
	unmarked_l7
		.update(
			RouteInfo::new()
				.with_identity(unmarked_l7_id, 0)
				.with_node(Some(node(4)))
				.with_available(false)
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("vis").await;
	assert_eq!(
		kio::clock::now(),
		before,
		"unsuppression must not wait on hold/quarantine"
	);
	drop(unmarked_l7);

	// 4. Two independent lite-06 publishers with different first non-anonymous hops never
	//    suppress each other.
	let _indep_e = peer_handle
		.announce(
			"indep",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[20, 21]))
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("indep").await;
	let _indep_l = peer_handle
		.announce(
			"indep",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[10, 30]))
				.with_node(Some(node(30)))
				.with_cost(50),
		)
		.unwrap();
	own.assert_next_wait();

	// 5. A chain starting with an anonymous hop ([0, 10, 11]) matches [10, 30] on its first
	//    non-anonymous hop 10 and is suppressed because 1 < 2 lite-06 hops.
	let _anon_e = peer_handle
		.announce(
			"anon-head",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[0, 10, 11]))
				.with_cost(2),
		)
		.unwrap();
	own.expect_next_active("anon-head").await;
	let _anon_l = peer_handle
		.announce(
			"anon-head",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[10, 30]))
				.with_node(Some(node(30)))
				.with_cost(50),
		)
		.unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.as_str() == "anon-head"
	));

	// 6. A lite-07 route that excludes a descendant under its prefix (`room/private`)
	//    must NOT suppress a legacy transit route at `room`, whereas an unrelated
	//    exclusion (`.stats`, as on cluster relay links) still suppresses `live/cam`.
	let _room_e = peer_handle
		.announce(
			"room",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[10]))
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("room").await;
	let _room_l_excluded = peer_handle
		.exclude("room/private")
		.unwrap()
		.announce(
			"room",
			RouteInfo::new()
				.with_identity("real-room-partial".parse().unwrap(), 0)
				.with_node(Some(node(40)))
				.with_cost(1),
		)
		.unwrap();
	own.assert_next_wait();

	let _cam_e = peer_handle
		.announce(
			"live/cam",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops_of(&[10]))
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("live/cam").await;
	let _cam_l_stats = peer_handle
		.exclude(".stats")
		.unwrap()
		.announce(
			"live/cam",
			RouteInfo::new()
				.with_identity("real-cam".parse().unwrap(), 0)
				.with_node(Some(node(41)))
				.with_cost(1),
		)
		.unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.as_str() == "live/cam"
	));
}

/// Only a claimant's exported way dominates a lite-06 transit route: the route layer sends
/// that way alone on, so an unmarked standby behind a marked exported way never reaches the
/// upstream readers a minted claim would, and suppressing it would hide the path from them.
/// Moving the export to the unmarked way (a lane flip on update) then suppresses it.
#[kio::test]
async fn own_cursor_dominance_counts_only_the_exported_way() {
	let producer = origin(99).produce();
	let mut own = producer.consume().with_node(NodeFilter::Own).routes();
	let legacy = producer.clone().with_link(Link::Peer).with_priority(Priority::new(-1));
	let lite07 = producer.clone().with_link(Link::Peer).with_priority(Priority::new(0));

	let legacy_id = crate::identity::minted();
	let _legacy = legacy
		.announce(
			"room",
			RouteInfo::new()
				.with_identity(legacy_id.clone(), 0)
				.with_hops(hops(&[10]))
				.with_cost(5),
		)
		.unwrap();
	own.expect_next_active("room").await;

	// One claim from relay 2 over two ways: a cheaper marked exported way and a costlier
	// unmarked standby.
	let claim = Identity::random();
	let way = |exported: bool, marked: bool, cost: u64| {
		RouteInfo::new()
			.with_identity(claim.clone(), 0)
			.with_node(Some(node_id(2)))
			.with_lane(Lane {
				primary: exported,
				exported,
				..Lane::default()
			})
			.with_marked(marked)
			.with_cost(cost)
	};
	let best = lite07.announce("room", way(true, true, 1)).unwrap();
	let standby = lite07.announce("room", way(false, false, 3)).unwrap();
	own.assert_next_wait();

	// The route layer moves the claim to the unmarked way, which upstream readers now see.
	best.update(way(false, true, 1)).unwrap();
	standby.update(way(true, false, 3)).unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.as_str() == "room" && announce.route.identity == Some(legacy_id)
	));
}

/// Every claimant's unmarked exported way dominates a peer-learned lite-06 transit route:
/// a scoped upstream is told the closest claim it may be told (`Router::stands`), so a
/// non-closest claimant's unmarked way reaches it while the closest is marked. A way
/// whose chain an upstream could not take once stamped twice never does.
#[kio::test]
async fn own_cursor_dominance_counts_every_claimants_unmarked_way_for_peer_routes() {
	let producer = origin(99).produce();
	let mut own = producer.consume().with_node(NodeFilter::Own).routes();
	let legacy = producer.clone().with_link(Link::Peer).with_priority(Priority::new(-1));
	let lite07 = producer.clone().with_link(Link::Peer).with_priority(Priority::new(0));

	let legacy_id = crate::identity::minted();
	let _legacy = legacy
		.announce(
			"room",
			RouteInfo::new()
				.with_identity(legacy_id.clone(), 0)
				.with_hops(hops(&[10]))
				.with_cost(5),
		)
		.unwrap();
	own.expect_next_active("room").await;

	let claim = Identity::random();
	let way = |relay: u64, primary: bool, exported: bool, marked: bool, chain: &[u64]| {
		RouteInfo::new()
			.with_identity(claim.clone(), 0)
			.with_node(Some(node_id(relay)))
			.with_hops(hops(chain))
			.with_lane(Lane {
				primary,
				exported,
				..Lane::default()
			})
			.with_marked(marked)
			.with_cost(2)
	};
	let long: Vec<u64> = (100..100 + crate::route::MAX_HOPS as u64 - 2).collect();
	// Relay 2's claim is the closest, over a marked way. Relay 3's exported way is marked
	// too, with an unmarked standby behind it; relay 4's is unmarked, but too long to export.
	let _closest = lite07.announce("room", way(2, true, true, true, &[2])).unwrap();
	let best = lite07.announce("room", way(3, false, true, true, &[3])).unwrap();
	let _standby = lite07.announce("room", way(3, false, false, false, &[3])).unwrap();
	let _long = lite07.announce("room", way(4, false, true, false, &long)).unwrap();
	own.assert_next_wait();

	// Relay 3's exported way loses its mark, so a scoped upstream hears relay 3's claim.
	best.update(way(3, false, true, false, &[3])).unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.as_str() == "room" && announce.route.identity == Some(legacy_id)
	));
}

/// Every claimant's exported way dominates an upstream-learned lite-06 transit route: the
/// minted claim would only reach peers, which hear every claimant's exported way. That
/// claimant's unexported standby still never dominates.
#[kio::test]
async fn own_cursor_dominance_counts_every_claimants_exported_way_for_upstream_routes() {
	let producer = origin(99).produce();
	let mut own = producer.consume().with_node(NodeFilter::Own).routes();
	let legacy = producer
		.clone()
		.with_link(Link::Upstream)
		.with_priority(Priority::new(-1));
	let lite07 = producer.clone().with_link(Link::Peer).with_priority(Priority::new(0));

	let legacy_id = crate::identity::minted();
	let _legacy = legacy
		.announce(
			"room",
			RouteInfo::new()
				.with_identity(legacy_id.clone(), 0)
				.with_hops(hops(&[10]))
				.with_cost(5),
		)
		.unwrap();
	own.expect_next_active("room").await;

	let claim = Identity::random();
	let way = |exported: bool, marked: bool, cost: u64| {
		RouteInfo::new()
			.with_identity(claim.clone(), 0)
			.with_node(Some(node_id(3)))
			.with_lane(Lane {
				primary: false,
				exported,
				..Lane::default()
			})
			.with_marked(marked)
			.with_cost(cost)
	};
	// A non-closest claimant's unexported standby never dominates.
	let _standby = lite07.announce("room", way(false, false, 3)).unwrap();
	own.assert_next_wait();

	// Its exported way does, marked or not.
	let _best = lite07.announce("room", way(true, true, 2)).unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.as_str() == "room" && announce.route.identity == Some(legacy_id)
	));
}

/// When a directly connected lite-06 publisher explicitly withdraws while a standby
/// covers its path, `OwnClaims` preserves `Change::Ended` for the old minted identity
/// instead of downgrading it to `Change::Lost`.
#[kio::test]
async fn own_claims_preserves_explicit_end_when_minted_publisher_has_backup() {
	use crate::route::node::{Change, Msg};
	use crate::route::relay::{Edit, Port, Role};

	let producer = origin(1).produce();
	let node = producer.route_node();

	// Connect a routing neighbour asking for the whole tree so we inspect `Msg::Claims`.
	let peer = node
		.connect(
			1,
			Port {
				cost: 1,
				priority: 0,
				upstream: false,
				local: false,
				view_local: false,
				role: Role::Routing(crate::route::NodeName {
					relay: crate::NodeId::new(2).unwrap(),
					marked: false,
				}),
			},
		)
		.unwrap();
	peer.recv(Msg::Ask(Edit {
		remove: Vec::new(),
		add: vec![kixel_net::Path::empty()],
	}))
	.unwrap();
	peer.flush();
	while peer.try_wire().is_some() {}

	let primary_id = crate::identity::minted();
	let backup_id = crate::identity::minted();
	let primary = producer
		.announce(
			"live",
			RouteInfo::new().with_identity(primary_id.clone(), 0).with_cost(1),
		)
		.unwrap();
	let _backup = producer
		.clone()
		.with_link(Link::Peer)
		.announce(
			"live",
			RouteInfo::new()
				.with_identity(backup_id.clone(), 0)
				.with_hops(hops(&[10]))
				.with_cost(2),
		)
		.unwrap();
	producer.route_node();
	while peer.try_wire().is_some() {}

	// Primary explicitly withdraws while backup is already standing by (`RouteKind::Restart`
	// with `lost == false`): the old minted identity must leave with `Change::Ended`.
	drop(primary);
	producer.route_node();

	let changes: Vec<_> = std::iter::from_fn(|| peer.try_wire())
		.flat_map(|msg| match msg {
			Msg::Claims { changes, .. } => changes,
			_ => Vec::new(),
		})
		.collect();
	assert!(
		changes
			.iter()
			.any(|((_, id), change)| *id == primary_id && *change == Change::Ended),
		"explicit end of minted primary must send Change::Ended, got {changes:?}"
	);
	assert!(
		changes
			.iter()
			.any(|((_, id), change)| *id == backup_id && matches!(change, Change::Live(_))),
		"backup must be announced live, got {changes:?}"
	);
}

/// A rooted `NodeFilter::Own` consumer still receives covering claims filed above its
/// root, and suppresses a dominated lite-06 covering claim while preserving local ones.
#[kio::test]
async fn rooted_own_cursor_receives_covering_claims() {
	let producer = origin(50).produce();
	let peer_handle = producer.clone().with_link(Link::Peer);
	let mut own = producer
		.consume()
		.scope("room/alice", &Prefixes::all())
		.unwrap()
		.covering()
		.with_node(NodeFilter::Own)
		.routes();

	let _covering_legacy = peer_handle
		.announce(
			"room",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops(&[10]))
				.with_cost(1),
		)
		.unwrap();
	own.expect_next_active("").await;

	// A real lite-07 claim at the same covering prefix `"room"` suppresses the legacy
	// covering claim with `RouteKind::Offline`.
	let l7 = peer_handle
		.announce(
			"room",
			RouteInfo::new()
				.with_identity("real-room".parse().unwrap(), 0)
				.with_node(Some(crate::route::NodeName {
					relay: crate::NodeId::new(2).unwrap(),
					marked: false,
				}))
				.with_cost(1),
		)
		.unwrap();
	assert!(matches!(
		own.expect_next().await,
		RouteEvent {
			kind: RouteKind::Offline,
			announce,
		} if announce.prefix.is_empty()
	));

	// Dropping the lite-07 claim unsuppresses the covering legacy claim.
	drop(l7);
	own.expect_next_active("").await;
}

/// Stacking marked or non-improving lite-07 claims at a prefix carrying a lite-06 peer
/// route skips `NodeFilter::Own` dominance recomputes in O(1).
#[kio::test]
async fn stacked_non_dominating_lite07_claims_skip_own_cursor_dominance_recompute() {
	let producer = origin(60).produce();
	let peer_handle = producer.clone().with_link(Link::Peer);
	let mut own = producer.consume().with_node(NodeFilter::Own).routes();

	let _legacy = peer_handle
		.announce(
			"hot",
			RouteInfo::new()
				.with_identity(crate::identity::minted(), 0)
				.with_hops(hops(&[10, 11]))
				.with_cost(5),
		)
		.unwrap();
	own.expect_next_active("hot").await;

	// Stack 200 marked lite-07 claims (cannot suppress an unmarked peer route).
	let mut guards = Vec::new();
	for i in 0..200u64 {
		let guard = peer_handle
			.announce(
				"hot",
				RouteInfo::new()
					.with_identity(format!("marked-{i}").parse().unwrap(), 0)
					.with_node(Some(crate::route::NodeName {
						relay: crate::NodeId::new(2 + i).unwrap(),
						marked: true,
					}))
					.with_marked(true)
					.with_cost(1),
			)
			.unwrap();
		guards.push(guard);
	}
	own.assert_next_wait();

	// Announce one unmarked minted lite-07 route for a different origin hop, then stack 200
	// worse-cost unmarked minted claims for that same hop; none can suppress `_legacy` or
	// change the best dominator after the first.
	for i in 0..200u64 {
		let guard = peer_handle
			.announce(
				"hot",
				RouteInfo::new()
					.with_identity(crate::identity::minted(), 0)
					.with_hops(hops(&[99, 200 + i]))
					.with_node(Some(crate::route::NodeName {
						relay: crate::NodeId::new(200 + i).unwrap(),
						marked: false,
					}))
					.with_cost(10 + i),
			)
			.unwrap();
		guards.push(guard);
	}
	own.assert_next_wait();
	drop(guards);
	own.assert_next_wait();
}

/// Each of `paths` as a [`Path`].
fn exact_paths(paths: &[&'static str]) -> Vec<Path> {
	paths.iter().map(|path| Path::from_static(path)).collect()
}

/// Whether `consumer` may request the path it names `path`.
fn permits(consumer: &Consumer, path: &'static str) -> bool {
	consumer
		.scope
		.permits(&consumer.root.join(&Path::from_static(path)).unwrap())
}

/// An exact scope lists and resolves its paths, but nothing beneath them, while its grant and
/// what it asks peers about stay prefixes.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_reaches_its_paths_but_nothing_beneath() {
	let producer = origin(1).produce();
	let _room = producer.route("t/room", RouteOptions::default()).unwrap();
	let _private = producer.route("t/room/private", RouteOptions::default()).unwrap();
	let _lobby = producer.route("t/lobby", RouteOptions::default()).unwrap();
	let _neighbour = producer.route("t/room2", RouteOptions::default()).unwrap();
	let exact = producer.consume().scope_exact("t", &exact_paths(&["room"])).unwrap();
	assert_eq!(exact.allowed(), scopes(&["room"]));

	let mut announced = exact.routes();
	announced.expect_next_active("room").await;
	announced.assert_next_wait();
	let mut covering = exact.clone().covering().routes();
	covering.expect_next_active("room").await;
	covering.assert_next_wait();

	exact.request("room", None).await.expect("resolves");
	for path in ["room/private", "room/private/x", "lobby", "room2"] {
		let refused = exact.request(path, None).now_or_never().expect("refused at once");
		assert!(
			matches!(refused, Err(Error::Stream(crate::StreamError::Unauthorized))),
			"{path}"
		);
		assert!(
			matches!(
				exact.follow(path, None),
				Err(Error::Stream(crate::StreamError::Unauthorized))
			),
			"{path}"
		);
	}

	// A broadcast published beneath later is never listed either.
	let _later = producer.route("t/room/later", RouteOptions::default()).unwrap();
	announced.assert_next_wait();
	covering.assert_next_wait();
}

/// A route covering an exact path still serves it, and is listed by a covering reader; a
/// claim beneath it is not.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_is_served_by_a_covering_claim() {
	let producer = origin(1).produce();
	let server = producer.forward("", RouteInfo::new()).unwrap();
	let _beneath = producer.forward("room/private", RouteInfo::new()).unwrap();
	let exact = producer.consume().scope_exact("", &exact_paths(&["room"])).unwrap();

	let mut covering = exact.clone().covering().routes();
	covering.expect_next_active("").await;
	covering.assert_next_wait();
	exact.routes().assert_next_wait();

	let through = exact.request("room", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "room");
	let source = broadcast::Info::new().produce();
	request.serve(&source);
	through.await.expect("resolves");
}

/// A covering root keeps a claim above a prefix scope when it serves one of its exact paths.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_covering_root_keeps_claim_above_reader() {
	let producer = origin(1).produce();
	let _claim = producer.forward("room", RouteInfo::new()).unwrap();
	let exact = producer
		.consume()
		.scope_exact("room/a", &exact_paths(&["", "b"]))
		.unwrap();
	let mut covering = exact.covering().routes();
	covering.expect_next_active("").await;
	covering.assert_next_wait();
}

/// A broadcast from a handle limited to exact `room` shadows nothing beneath it: a request for
/// `room/x` falls through to a broader claim, as it does past a claim from that handle.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_broadcast_lets_paths_beneath_it_fall_through() {
	let producer = origin(1).produce();
	let server = producer.forward("", RouteInfo::new()).unwrap();
	let exact = producer.scope_exact("", &exact_paths(&["room"])).unwrap();
	let room = exact.route("room", RouteOptions::default()).unwrap();
	room.announce().unwrap();
	let consumer = producer.consume();

	let through = consumer.request("room/x", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "room/x");
	let source = broadcast::Info::new().produce();
	request.serve(&source);
	through.await.expect("resolves");

	let table = producer.shared.read();
	let best = table.best_route(&Path::from_static("room"), Horizon::default(), &HashSet::new(), |_| {
		true
	});
	assert!(
		best.is_some_and(|entry| entry.source.is_some()),
		"room is the broadcast's"
	);
}

/// A broadcast serves only its own path, so it shadows none of its handle's other exact paths
/// either: a request for one beneath it falls through to a broader claim.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_broadcast_lets_nested_exact_paths_fall_through() {
	let producer = origin(1).produce();
	let server = producer.forward("", RouteInfo::new()).unwrap();
	let exact = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
	let _room = exact.route("room", RouteOptions::default()).unwrap();
	let consumer = producer.consume();

	for path in ["room/a/b", "room/a", "room/a/b/c"] {
		let through = consumer.request(path, None);
		let request = queued(&server).await;
		assert_eq!(request.path().as_str(), path);
		let source = broadcast::Info::new().produce();
		request.serve(&source);
		through.await.expect("resolves");
	}

	// The handle still publishes at the nested path itself, which then wins there.
	let _nested = exact.route("room/a/b", RouteOptions::default()).unwrap();
	let table = producer.shared.read();
	let best = table.best_route(
		&Path::from_static("room/a/b"),
		Horizon::default(),
		&HashSet::new(),
		|_| true,
	);
	assert!(
		best.is_some_and(|entry| entry.source.is_some()),
		"room/a/b is the broadcast's"
	);
}

/// A listing rooted beneath such a broadcast presents the claim a request there resolves to, not
/// the broadcast, which still shadows it when its handle has no exact paths.
#[kio::test]
async fn scope_exact_broadcast_leaves_a_listing_rooted_beneath_it_to_a_broader_claim() {
	for limited in [true, false] {
		let producer = origin(1).produce();
		let claim = producer.claim("", RouteOptions::default()).unwrap();
		let handle = match limited {
			true => producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap(),
			false => producer.clone(),
		};
		let room = handle.route("room", RouteOptions::default()).unwrap();
		for root in ["room/a", "room/a/b", "room/a/b/c"] {
			let rooted = producer.consume().scope(root, &Prefixes::all()).unwrap();
			let event = rooted.covering().routes().expect_next().await;
			let expected = match limited {
				true => claim.identity(),
				false => room.identity(),
			};
			assert_eq!(*event.announce.route.identity(), expected, "{root}, limited {limited}");
		}
	}
}

/// The same beneath an exact path for the claim of its handle: it serves nothing there, so a
/// listing rooted there presents a broader claim, or nothing.
#[kio::test]
async fn scope_exact_claim_leaves_a_listing_rooted_beneath_it_to_a_broader_claim() {
	for broader in [true, false] {
		let producer = origin(1).produce();
		let claim = broader.then(|| producer.claim("", RouteOptions::default()).unwrap());
		let exact = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
		let _own = exact.claim("", RouteOptions::default()).unwrap();
		let rooted = producer.consume().scope("room/a/x", &Prefixes::all()).unwrap();
		let mut routes = rooted.covering().routes();
		match claim {
			Some(claim) => {
				let event = routes.expect_next().await;
				assert_eq!(*event.announce.route.identity(), claim.identity());
			}
			None => {
				let next =
					kio::clock::timeout(Duration::from_secs(1), kio::wait(|waiter| routes.poll_next(waiter))).await;
				assert!(next.is_err(), "{next:?}");
			}
		}
	}
}

/// Wherever a claim from an exact handle is filed, a listing presents it at and beneath every
/// path as a request there resolves: at an exact path it covers, and nowhere else.
#[kio::test]
async fn scope_exact_claims_are_listed_where_requests_reach_them() {
	let lists: [&[&'static str]; 4] = [
		&["room"],
		&["room", "room/a/b"],
		&["room/a/b"],
		&["room", "room/a", "room/a/b"],
	];
	let roots = ["room", "room/x", "room/a", "room/a/x", "room/a/b", "room/a/b/c"];
	for exact in lists {
		for prefix in ["", "room", "room/a", "room/a/b"] {
			for broader in [true, false] {
				let producer = origin(1).produce();
				let broad = broader.then(|| producer.claim("", RouteOptions::default()).unwrap());
				let handle = producer.scope_exact("", &exact_paths(exact)).unwrap();
				let Ok(own) = handle.claim(prefix, RouteOptions::default()) else {
					assert!(
						!exact
							.iter()
							.any(|path| Path::from_static(path).has_prefix(&Path::from_static(prefix)))
					);
					continue;
				};
				for root in roots {
					let case = format!("exact {exact:?}, claim {prefix:?}, broader {broader}, root {root}");
					let serves =
						exact.contains(&root) && Path::from_static(root).has_prefix(&Path::from_static(prefix));
					let expected: Vec<_> = match serves && (!broader || !prefix.is_empty()) {
						true => vec![own.identity()],
						false if serves => vec![own.identity(), broad.as_ref().unwrap().identity()],
						false => broad.iter().map(|claim| claim.identity()).collect(),
					};
					let rooted = producer.consume().scope(root, &Prefixes::all()).unwrap();
					let mut routes = rooted.covering().routes();
					let mut shown = Vec::new();
					while let Ok(event) =
						kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter)))
							.await
					{
						let event = event.unwrap();
						if event.announce.prefix.is_empty() {
							shown.push(event.announce.route.identity().clone());
						}
					}
					assert_eq!(shown.len(), usize::from(!expected.is_empty()), "{case}");
					assert!(shown.iter().all(|identity| expected.contains(identity)), "{case}");
				}
			}
		}
	}
}

/// A producer limited to exact paths publishes only at them, and a claim it makes serves only
/// them, wherever it is filed.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_publishes_and_serves_only_its_paths() {
	let producer = origin(1).produce();
	let exact = producer.scope_exact("t", &exact_paths(&["room"])).unwrap();
	assert!(matches!(
		exact.route("room/private", RouteOptions::hidden()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		exact.claim("room/private", RouteOptions::default()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	// A claim of everything is filed at the exact path and serves only it.
	let claim = exact.claim("", RouteOptions::default()).unwrap();
	let consumer = producer.consume();
	let through = consumer.request("t/room", None);
	let request = queued(&claim).await;
	let source = broadcast::Info::new().produce();
	request.serve(&source);
	through.await.expect("resolves");
	// Bounded, so a claim that wrongly takes the request fails here rather than waiting forever.
	let err = kio::clock::timeout(Duration::from_secs(1), consumer.request("t/room/private", None))
		.await
		.expect("answered at once")
		.err()
		.unwrap();
	assert!(matches!(err, Error::Stream(crate::StreamError::Unroutable)), "{err:?}");
	assert!(claim.poll_requested(&kio::Waiter::noop()).is_pending());

	let _room = exact.route("room", RouteOptions::hidden()).unwrap();
}

/// Composing an exact scope with any other narrowing never widens it.
#[test]
fn scope_exact_only_narrows() {
	let (producer, _driver) = Producer::new(Config::from(origin(1)));
	let exact = (producer.consume())
		.scope_exact("", &exact_paths(&["room", "room/a/b"]))
		.unwrap();
	assert!(permits(&exact, "room"));
	assert!(permits(&exact, "room/a/b"));
	for path in ["room/a", "room/a/b/c", "room/x", "lobby"] {
		assert!(!permits(&exact, path), "{path}");
	}

	// A prefix scope keeps the exact paths within it.
	let inner = exact.scope("room/a", &Prefixes::all()).unwrap();
	assert!(permits(&inner, "b"));
	assert!(!permits(&inner, ""));
	assert!(!permits(&inner, "c"));
	let widened = exact.scope("", &Prefixes::all()).unwrap();
	assert!(!permits(&widened, "room/a"));
	assert!(matches!(
		exact.scope("room/x", &Prefixes::all()),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));

	// Another exact scope keeps the paths in both.
	let narrower = exact.scope_exact("", &exact_paths(&["room", "lobby"])).unwrap();
	assert!(permits(&narrower, "room"));
	assert!(!permits(&narrower, "room/a/b"));
	assert!(!permits(&narrower, "lobby"));
	assert!(matches!(
		exact.scope_exact("", &exact_paths(&["room/a"])),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		producer.consume().scope_exact("", &[]),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	// A prefix scope first limits which paths an exact one may name.
	let prefixed = producer.consume().scope("", &scopes(&["room"])).unwrap();
	assert!(matches!(
		prefixed.scope_exact("", &exact_paths(&["lobby"])),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	let rooted = prefixed.scope_exact("room", &exact_paths(&["", "a"])).unwrap();
	assert!(permits(&rooted, ""));
	assert!(permits(&rooted, "a"));
	assert!(!permits(&rooted, "b"));

	let excluded = exact.exclude("room/a/b").unwrap();
	assert!(!permits(&excluded, "room/a/b"));
	assert!(permits(&excluded, "room"));

	// Past the depth limit, or holding a `*`, is refused.
	let deep = Path::new(vec!["d"; Path::MAX_PARTS].join("/").as_str()).unwrap();
	assert!(matches!(
		producer.consume().scope_exact("x", &[deep]),
		Err(Error::BoundsExceeded(_))
	));
	// Within the segment limit, but past it on the wire, where an escaped `/` counts as one more.
	let mut parts = vec!["d"; Path::MAX_PARTS - 1];
	parts.push(r"a\/b");
	let escaped = Path::new(parts.join("/").as_str()).unwrap();
	assert!(matches!(
		producer.consume().scope_exact("", &[escaped]),
		Err(Error::BoundsExceeded(_))
	));
	assert!(matches!(
		producer.consume().scope_exact("", &exact_paths(&["a*"])),
		Err(Error::Path(path::Error::Wildcard))
	));
	assert!(matches!(
		producer.consume().scope_exact("r*", &exact_paths(&["a"])),
		Err(Error::Path(path::Error::Wildcard))
	));

	// A mount reads a whole subtree, which an exact scope never reaches; an exact mount reads
	// only its target, which the scope must reach itself.
	let publisher = producer.scope_exact("", &exact_paths(&["room"])).unwrap();
	assert!(matches!(
		publisher.mount("view", "room"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		publisher.mount_exact("view", "room/a"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	let mounted = publisher.mount_exact("view", "room").unwrap();
	assert!(!permits(&mounted.consume(), "view"));
	assert!(permits(&mounted.consume(), "room"));
}

/// An exact mount presents and resolves its target at its point, never what lies beneath
/// either, and is read-only like any mount.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_exact_reads_only_the_target_itself() {
	let producer = origin(1).produce();
	let _target = producer.route("src/room", RouteOptions::default()).unwrap();
	let _beneath = producer.route("src/room/x", RouteOptions::default()).unwrap();
	let mounted = producer.mount_exact("view", "src/room").unwrap();
	let view = mounted.scope("", &scopes(&["view"])).unwrap().consume();

	let mut announced = view.routes();
	announced.expect_next_active("view").await;
	announced.assert_next_wait();
	let mut covering = view.clone().covering().routes();
	covering.expect_next_active("view").await;
	covering.assert_next_wait();
	let mut inside = view.scope("view", &Prefixes::all()).unwrap().routes();
	inside.expect_next_active("").await;
	inside.assert_next_wait();

	let resolved = view.request("view", None).await.expect("resolves");
	assert_eq!(resolved.info().path.as_str(), "view");
	for path in ["view/x", "view/x/y"] {
		let refused = view.request(path, None).now_or_never().expect("refused at once");
		assert!(
			matches!(refused, Err(Error::Stream(crate::StreamError::Unauthorized))),
			"{path}"
		);
		assert!(matches!(
			view.follow(path, None),
			Err(Error::Stream(crate::StreamError::Unauthorized))
		));
	}
	view.scope("view/x", &Prefixes::all())
		.unwrap()
		.routes()
		.assert_next_wait();

	// Read-only at and beneath the point, as any mount.
	for path in ["view", "view/x"] {
		assert!(
			matches!(
				mounted.route(path, RouteOptions::hidden()),
				Err(Error::Stream(crate::StreamError::Unauthorized))
			),
			"{path}"
		);
		assert!(
			matches!(
				mounted.forward(path, RouteInfo::new()),
				Err(Error::Stream(crate::StreamError::Unauthorized))
			),
			"{path}"
		);
	}

	// A broadcast published beneath the target later is never presented under the point.
	let _later = producer.route("src/room/later", RouteOptions::default()).unwrap();
	announced.assert_next_wait();
	covering.assert_next_wait();
}

/// A claim covering an exact mount's target serves a request for its point.
#[kio::test]
#[cfg(feature = "async")]
async fn mount_exact_is_served_by_a_covering_claim() {
	let producer = origin(1).produce();
	let server = producer.forward("src", RouteInfo::new()).unwrap();
	let view = producer.mount_exact("view", "src/room").unwrap().consume();

	let through = view.request("view", None);
	let request = queued(&server).await;
	assert_eq!(request.path().as_str(), "src/room");
	let source = broadcast::Info::new().produce();
	request.serve(&source);
	assert_eq!(through.await.expect("resolves").info().path.as_str(), "view");
	assert!(server.poll_requested(&kio::Waiter::noop()).is_pending());
}

/// An exact mount takes the same validation and overlap rules as a mount, except that only its
/// target itself must be reachable.
#[test]
fn mount_exact_validates_as_a_mount() {
	let (producer, _driver) = Producer::new(Config::from(origin(1)));
	for (at, target) in [("a", "a/b"), ("a/b", "a"), ("a", "a")] {
		assert!(
			matches!(producer.mount_exact(at, target), Err(Error::Duplicate)),
			"{at} -> {target}"
		);
	}
	let mounted = producer.mount_exact("p1/.svc", ".svc/p1").unwrap();
	assert!(matches!(mounted.mount("p1/.svc/x", ".other"), Err(Error::Duplicate)));
	assert!(matches!(mounted.mount_exact("p2", "p1/.svc"), Err(Error::Duplicate)));
	assert!(matches!(
		mounted.mount_exact(".svc/p1/x", ".other"),
		Err(Error::Duplicate)
	));
	mounted.mount_exact("p2/.svc", ".svc/p1").unwrap();

	let project = producer.scope("", &scopes(&["p1"])).unwrap();
	assert!(matches!(
		project.mount_exact("p1/.svc", ".svc/p1"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	// An excluded subtree at or above the target is refused; beneath it, nothing is read.
	assert!(matches!(
		producer.exclude("src").unwrap().mount_exact("view", "src/room"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	producer
		.exclude("src/room/x")
		.unwrap()
		.mount_exact("view", "src/room")
		.unwrap();
	let over = vec!["d"; Path::MAX_PARTS + 1].join("/");
	assert!(matches!(
		producer.mount_exact(over.as_str(), "t"),
		Err(Error::BoundsExceeded(_))
	));
}

/// A lite-07 session decides what it shows its peer through `reaches`, `covers`, and
/// `mounted`: a handle limited to exact `room` reaches the claims serving `room`, never
/// `room/private`, and covers no subtree, so it never answers as the whole tree.
#[test]
fn scope_exact_limits_what_a_session_reaches() {
	let (producer, _driver) = Producer::new(Config::from(origin(1)));
	let exact = producer.consume().scope_exact("", &exact_paths(&["room"])).unwrap();
	assert!(exact.reaches(&Path::from_static("room")));
	assert!(exact.reaches(&Path::empty()));
	assert!(!exact.reaches(&Path::from_static("room/private")));
	assert!(!exact.reaches(&Path::from_static("lobby")));
	assert!(!exact.covers(&Path::from_static("room")));
	assert!(!exact.covers(&Path::empty()));
	assert!(
		producer
			.consume()
			.scope("", &scopes(&["room"]))
			.unwrap()
			.covers(&Path::from_static("room"))
	);

	// Through a mount, the exact path is named as the handle sees it.
	let through = (producer.mount("view", "src").unwrap().consume())
		.scope_exact("", &exact_paths(&["view"]))
		.unwrap();
	assert!(through.reaches(&Path::from_static("view")));
	assert!(!through.reaches(&Path::from_static("view/x")));
	let interests: Vec<_> = (through.mounted(&Path::empty()).into_iter())
		.map(|mounted| mounted.interest)
		.collect();
	assert_eq!(interests, [Path::from_static("src")]);
	// One above the mount point leaves the mount out.
	let above = (producer.mount("view/m", "src").unwrap().consume())
		.scope_exact("", &exact_paths(&["view"]))
		.unwrap();
	assert!(above.mounted(&Path::empty()).is_empty());

	let mount = producer.mount_exact("view", "src").unwrap().consume();
	assert!(mount.reaches(&Path::from_static("view")));
	assert!(!mount.reaches(&Path::from_static("view/x")));
	assert!(!mount.covers(&Path::from_static("view")));
	assert!(mount.mounted(&Path::from_static("view/x")).is_empty());
	let interests: Vec<_> = (mount.mounted(&Path::empty()).into_iter())
		.map(|mounted| mounted.interest)
		.collect();
	assert_eq!(interests, [Path::from_static("src")]);
}

/// The prefix of the next route `routes` starts.
async fn next_start(routes: &mut Routes) -> String {
	let event = routes.expect_next().await;
	assert_eq!(event.kind, RouteKind::Start, "{event:?}");
	event.announce.prefix.to_string()
}

/// A narrowing that drops an exact path also drops the prefix that held it, so the handle never
/// keeps a prefix its exact paths left nothing in: no mount reads beneath it, no grant or wire
/// interest names it, and it covers nothing there. The order of the narrowings does not matter.
#[kio::test]
async fn scope_exact_never_keeps_a_prefix_it_dropped() {
	let producer = origin(1).produce();
	let _beneath = producer.route("room/a/x", RouteOptions::default()).unwrap();
	let stale = (producer.scope_exact("", &exact_paths(&["room", "lobby"])).unwrap())
		.scope("", &scopes(&["room/a", "lobby"]))
		.unwrap();
	let variant = (producer.scope("", &scopes(&["room/a", "lobby"])).unwrap())
		.scope_exact("", &exact_paths(&["room", "lobby"]))
		.unwrap();
	for handle in [&stale, &variant] {
		assert_eq!(handle.allowed(), scopes(&["lobby"]));
		assert!(matches!(
			handle.mount("lobby", "room/a/x"),
			Err(Error::Stream(crate::StreamError::Unauthorized))
		));
		assert!(!handle.consume().covers(&Path::from_static("room/a")));
		assert!(!handle.consume().reaches(&Path::from_static("room/a/x")));
		handle.consume().covering().routes().assert_next_wait();
	}
}

/// Exact paths above a mount point leave the mount to those inside it: through the mount, the
/// handle lists and reaches only the exact paths inside it.
#[kio::test]
async fn scope_exact_above_and_inside_a_mount() {
	let producer = origin(1).produce();
	let _above = producer.route("a", RouteOptions::default()).unwrap();
	let _inside = producer.route("t/c", RouteOptions::default()).unwrap();
	let _beside = producer.route("t/d", RouteOptions::default()).unwrap();
	let exact = (producer.mount("a/b", "t").unwrap().consume())
		.scope_exact("", &exact_paths(&["a", "a/b/c"]))
		.unwrap();
	assert!(permits(&exact, "a/b/c"));
	assert!(!permits(&exact, "a/b/d"));
	assert!(exact.reaches(&Path::from_static("a/b/c")));
	let interests: Vec<_> = (exact.mounted(&Path::empty()).into_iter())
		.map(|mounted| mounted.interest)
		.collect();
	assert_eq!(interests, [Path::from_static("t")]);

	let mut announced = exact.routes();
	let mut listed = vec![next_start(&mut announced).await, next_start(&mut announced).await];
	listed.sort();
	assert_eq!(listed, ["a", "a/b/c"]);
	announced.assert_next_wait();
}

/// A listing that is not covering shows a route only at an exact path, not at a path between
/// two nested ones; a covering listing shows that route too, since it serves the deeper one.
#[kio::test]
async fn scope_exact_lists_only_its_paths_between_nested_ones() {
	let producer = origin(1).produce();
	let _routes: Vec<_> = ["room", "room/a", "room/a/b", "room/a/c"]
		.into_iter()
		.map(|path| producer.route(path, RouteOptions::default()).unwrap())
		.collect();
	let exact = (producer.consume())
		.scope_exact("", &exact_paths(&["room", "room/a/b"]))
		.unwrap();

	let mut announced = exact.routes();
	let mut listed = vec![next_start(&mut announced).await, next_start(&mut announced).await];
	listed.sort();
	assert_eq!(listed, ["room", "room/a/b"]);
	announced.assert_next_wait();

	let mut covering = exact.clone().covering().routes();
	let mut listed = vec![
		next_start(&mut covering).await,
		next_start(&mut covering).await,
		next_start(&mut covering).await,
	];
	listed.sort();
	assert_eq!(listed, ["room", "room/a", "room/a/b"]);
	covering.assert_next_wait();
}

/// A claim between two nested exact paths is filed at the exact path beneath it, so other
/// readers list it where it serves, rather than at a path the exact limit hides.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_files_a_claim_between_nested_paths_at_the_deeper_one() {
	let producer = origin(1).produce();
	let exact = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
	let claim = exact.claim("room/a", RouteOptions::default()).unwrap();

	let consumer = producer.consume();
	let mut announced = consumer.routes();
	assert_eq!(next_start(&mut announced).await, "room/a/b");
	announced.assert_next_wait();

	let through = consumer.request("room/a/b", None);
	let request = queued(&claim).await;
	assert_eq!(request.path().as_str(), "room/a/b");
	let source = broadcast::Info::new().produce();
	request.serve(&source);
	through.await.expect("resolves");

	// A claim at an exact path is filed there too. At the deeper one, the more specific
	// claim stays listed.
	let _room = exact.claim("room", RouteOptions::default()).unwrap();
	assert_eq!(next_start(&mut announced).await, "room");
}

/// A claim made here at an exact path is filed there and at each exact path beneath it, so a
/// reader between the two learns of the deeper one. A peer's announcement there, which may be a
/// broadcast, is filed there alone.
#[test]
fn a_claim_at_an_exact_path_is_filed_at_those_beneath_it_too() {
	let exact = Exact::of(exact_paths(&["room", "room/a", "room/a/b"])).unwrap();
	let peer = |requested: &'static str| {
		(exact
			.filed(&Path::from_static(requested), false, |_| true, |_| true)
			.unwrap())
		.into_iter()
		.map(|(path, below)| (path.to_string(), below))
		.collect::<Vec<_>>()
	};
	assert_eq!(peer("room"), [("room".to_string(), 0)]);
	assert_eq!(peer("room/a"), [("room/a".to_string(), 0)]);
	assert_eq!(
		peer(""),
		[
			("room".to_string(), 1),
			("room/a".to_string(), 2),
			("room/a/b".to_string(), 3)
		]
	);
	let filed = |requested: &'static str| {
		(exact
			.filed(&Path::from_static(requested), true, |_| true, |_| true)
			.unwrap())
		.into_iter()
		.map(|(path, below)| (path.to_string(), below))
		.collect::<Vec<_>>()
	};
	assert_eq!(
		filed("room"),
		[
			("room".to_string(), 0),
			("room/a".to_string(), 1),
			("room/a/b".to_string(), 2)
		]
	);
	assert_eq!(
		filed("room/a"),
		[("room/a".to_string(), 0), ("room/a/b".to_string(), 1)]
	);
	assert_eq!(
		filed(""),
		[
			("room".to_string(), 1),
			("room/a".to_string(), 2),
			("room/a/b".to_string(), 3)
		]
	);
}

/// Filing within exact paths reads only those beneath the requested path, and finds the same ones
/// a scan of every exact path does, as does asking whether a path reaches one, over every set of
/// them drawn from one small tree whose near-sibling names sort between a path and its children.
#[test]
fn an_exact_filing_finds_the_paths_a_full_scan_does() {
	const PATHS: [&str; 10] = ["", "a", "a/b", r"a/b\/c", "a/b/c", "a!", "a!/b", "a0", "b", "b/a"];
	let scopes = ["", "a", "a/b", "b/a"].map(|prefix| Prefixes::from(prefix.parse::<crate::Prefix>().unwrap()));
	for picks in 1u32..1 << PATHS.len() {
		let paths = (PATHS.iter().enumerate())
			.filter(|(i, _)| picks & (1 << i) != 0)
			.map(|(_, path)| Path::new(path).unwrap())
			.collect();
		let exact = Exact::of(paths).unwrap();
		let paths = exact.paths().unwrap();
		for requested in PATHS {
			let requested = Path::new(requested).unwrap();
			let reaches = paths.iter().any(|path| path.has_prefix(&requested));
			assert_eq!(exact.reaches(&requested), reaches, "{requested} in {exact:?}");
			for scope in &scopes {
				let covers = |path: &Path| scope.matches(path.as_str());
				let scanned: Vec<(Path, u8)> = (paths.iter())
					.filter(|path| path.has_prefix(&requested) && covers(path))
					.map(|path| {
						let below = (path.parts().count() - requested.parts().count()) as u8;
						(path.clone(), below)
					})
					.collect();
				let filed = exact.filed(&requested, true, covers, |_| true).unwrap();
				assert_eq!(filed, scanned, "{requested} in {exact:?} under {scope:?}");
			}
		}
	}
}

/// Several exact paths read through a mount stay sorted under its target, so each is found
/// there; a neighbour of the mount point is not the mount's.
#[test]
fn exact_paths_stay_sorted_through_a_mount() {
	let mount = Mount {
		at: Path::from_static("m"),
		target: Path::from_static("a/t"),
		exact: false,
	};
	let exact = Exact::of(exact_paths(&["m/b", "m-x", "m/a/c", "m", "m/a", "z"])).unwrap();
	let through = exact.through(&mount).unwrap();
	assert_eq!(
		through.paths().unwrap(),
		exact_paths(&["a/t", "a/t/a", "a/t/a/c", "a/t/b"])
	);
	for path in ["a/t", "a/t/a", "a/t/a/c", "a/t/b"] {
		assert!(through.admits(&Path::from_static(path)), "{path}");
	}
	assert!(!through.admits(&Path::from_static("a/t/c")));
}

/// An exact path the handle cannot reach, excluded or beneath an exact mount's point, counts as
/// none: a call naming only such paths is refused, and one naming another keeps only that one.
#[test]
fn scope_exact_refuses_paths_it_cannot_reach() {
	let producer = origin(1).produce();
	let excluded = producer.consume().exclude("room").unwrap();
	assert!(matches!(
		excluded.scope_exact("", &exact_paths(&["room"])),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	assert!(matches!(
		excluded.scope_exact("", &exact_paths(&["room/a"])),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	let kept = excluded.scope_exact("", &exact_paths(&["room", "lobby"])).unwrap();
	assert_eq!(
		kept.allowed(),
		Prefixes::from("lobby".parse::<crate::Prefix>().unwrap())
	);

	let mounted = producer.mount_exact("view", "room").unwrap();
	assert!(matches!(
		mounted.scope_exact("", &exact_paths(&["view/x"])),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
	mounted.scope_exact("", &exact_paths(&["view"])).unwrap();
}

/// A handle whose prefix lies beneath an exact mount's point reaches nothing there: the mount
/// shows only its target, at its point, so neither a request nor a listing finds the broadcast
/// beneath the target.
#[kio::test]
async fn scope_beneath_an_exact_mount_point_reaches_nothing() {
	let producer = origin(1).produce();
	let _beneath = producer.route("room/x", RouteOptions::default()).unwrap();
	let _covering = producer.forward("room", RouteInfo::new()).unwrap();
	let mounted = producer.mount_exact("view", "room").unwrap();
	let consumer = mounted
		.consume()
		.scope("", &"view/x".parse::<crate::Prefix>().unwrap().into())
		.unwrap();
	assert!(!permits(&consumer, "view/x"));
	consumer.routes().assert_next_wait();
	consumer.clone().covering().routes().assert_next_wait();
}

/// A handle limited to exact paths never routes for the whole tree, even when its exact path is
/// the root.
#[test]
fn scope_exact_never_routes_the_whole_tree() {
	let config = Config {
		proxy: true,
		..Config::from(origin(1))
	};
	let (producer, _driver) = Producer::new(config);
	let subscribe = producer.clone().with_link(Link::Peer);
	assert!(producer.consume().node_id(&subscribe).is_some());
	let exact = producer.consume().scope_exact("", &[Path::empty()]).unwrap();
	assert_eq!(exact.node_id(&subscribe), None);
}

/// A route entry from a producer limited to exact paths authorizes only those, never its whole
/// subtree.
#[test]
fn an_exact_entry_never_authorizes_its_subtree() {
	let room = Path::from_static("room");
	let mut entry = ranked_entry(&room, 1, [0; 8]);
	assert!(entry.authorizes_subtree());
	entry.exact = Exact::of(vec![room.clone()]).unwrap();
	assert!(!entry.authorizes_subtree());
	assert!(entry.authorizes(&room));
	assert!(!entry.authorizes(&Path::from_static("room/x")));
}

/// The exact paths a route covers are found by name, not by text: a neighbour that sorts between
/// a path and those beneath it does not hide them.
#[test]
fn exact_paths_are_found_among_their_neighbours() {
	let exact = Exact::of(exact_paths(&["room-x/a", "room/a/b", "room2", "room"])).unwrap();
	for (path, reaches) in [
		("", true),
		("room", true),
		("room/a", true),
		("room/a/b", true),
		("room/a/b/c", false),
		("room/b", false),
		("room-x", true),
		("room2", true),
		("room2/x", false),
		("roo", false),
	] {
		assert_eq!(exact.reaches(&Path::from_static(path)), reaches, "{path}");
	}
	assert!(exact.admits(&Path::from_static("room")));
	assert!(exact.admits(&Path::from_static("room/a/b")));
	assert!(!exact.admits(&Path::from_static("room/a")));

	// Without `room` itself, the neighbours `room-x/a` and `room2` sort between `room` and the
	// paths beneath it, which are still found.
	let exact = Exact::of(exact_paths(&["room-x/a", "room/a/b", "room2"])).unwrap();
	assert!(exact.reaches(&Path::from_static("room")));
	assert!(!exact.reaches(&Path::from_static("room-")));
}

/// A large exact set narrows and answers by lookup.
#[test]
fn scope_exact_takes_a_large_set() {
	let (producer, _driver) = Producer::new(Config::from(origin(1)));
	let paths: Vec<Path> = (0..20_000)
		.map(|i| Path::new(format!("room/{i}").as_str()).unwrap())
		.collect();
	let exact = producer.consume().scope_exact("", &paths).unwrap();
	assert!(permits(&exact, "room/19999"));
	assert!(!permits(&exact, "room/20000"));
	assert!(!permits(&exact, "room"));
	assert!(exact.reaches(&Path::from_static("room")));
	let narrower = exact.scope_exact("", &paths[..10_000]).unwrap();
	assert!(permits(&narrower, "room/9999"));
	assert!(!permits(&narrower, "room/10000"));
}

/// The route a cursor rooted at `root` presents there, scanned the way the table ranked it
/// before the root's routes were indexed: every route covering `root`, then the epochs and
/// closest ways of the visible ones, then the most specific claim and its [`route_order`].
fn scanned_best_at_root(
	table: &RouteTable,
	root: &Path,
	own: bool,
	visible: impl Fn(&RouteEntry) -> bool,
) -> Option<u64> {
	let visible = table.covering(root).filter(|entry| {
		entry.live()
			&& visible(entry)
			&& entry.authorizes(root)
			&& !(own
				&& table
					.node(&entry.prefix)
					.is_some_and(|entries| entries.dominated(entry)))
	});
	let epochs = Epochs::of(visible.clone());
	let eligible = visible.filter(|entry| !epochs.superseded(entry));
	let closest = Closest::of(eligible.clone());
	eligible
		.filter(|entry| !closest.standby(entry))
		.min_by_key(|entry| {
			(
				Reverse(entry.specificity()),
				!entry.serves(root),
				route_order(root, entry),
			)
		})
		.map(|entry| entry.id)
}

/// One higher epoch filed last supersedes every cheaper copy, including a whole root front.
/// More stale copies must not make us check the winner's visibility once per copy.
#[test]
fn root_superseded_copies() {
	let prefix = Path::from_static("room");
	let root = Path::from_static("room/job");
	let checks = |copies: u64, registered: bool| {
		let mut table = RouteTable::default();
		for id in 0..=copies {
			let epoch = u8::from(id == copies);
			table.insert(ranked_entry(&prefix, id, [0, epoch, 1 + epoch, 0, 0, 0, 1, 1]));
		}
		if registered {
			table.add_root(&root);
		}
		let checks = std::cell::Cell::new(0);
		let winner = table.best_at_root(&root, false, |_, entry| {
			if entry.epoch == 1 {
				checks.set(checks.get() + 1);
			}
			entry.live()
		});
		assert_eq!(winner.map(|entry| entry.id), Some(copies));
		checks.get()
	};
	for registered in [false, true] {
		let front = Rooted::DEPTH as u64;
		assert_eq!(checks(front * 2, registered), checks(front * 4, registered));
	}
}

/// A route for [`rooted_ranking_matches_a_full_scan`]: [`ranked_entry`] at one of the prefixes
/// covering `a/b` (or beneath it), some serving, some lite-06 transit or local, some excluding
/// the root.
fn rooted_entry(id: u64, seed: [u8; 8], place: u8) -> RouteEntry {
	const PREFIXES: [&str; 4] = ["", "a", "a/b", "a/b/c"];
	let prefix = Path::from_static(PREFIXES[usize::from(place % 4)]);
	let mut entry = ranked_entry(&prefix, id, seed);
	if (place / 4).is_multiple_of(3) {
		entry.server = Some(kio::Shared::default());
	}
	entry.link = match place / 12 % 4 {
		0 => Link::Upstream,
		1 => Link::Local,
		_ => Link::Peer,
	};
	// Some producers may not serve the root, or only beneath it.
	entry.unserved = match place / 48 {
		0 => Arc::from([Path::from_static("a/b")]),
		1 => Arc::from([Path::from_static("a/b/c")]),
		_ => Arc::from([]),
	};
	// A claim is never shown above the root of the table.
	entry.lane.above = entry.lane.above.min(prefix.parts().count() as u8);
	entry
}

proptest::proptest! {
	/// What a cursor presents at its own root, walking the front of the root's ranking, matches
	/// a scan of every route covering the root, with claims stacked at the root and above it,
	/// shown above where they are filed, superseded across filings, and standing by across them.
	/// More routes are stacked above than a front holds, so departures drain it and cursors that
	/// see few of them rank past it; a root no cursor registered scans.
	#[test]
	fn rooted_ranking_matches_a_full_scan(
		seeds in proptest::collection::vec((proptest::array::uniform8(proptest::prelude::any::<u8>()), proptest::prelude::any::<u8>()), 1..64),
		edits in proptest::collection::vec((proptest::prelude::any::<u8>(), proptest::array::uniform8(proptest::prelude::any::<u8>()), proptest::prelude::any::<u8>()), 0..64),
		hide in 0u64..5,
		early in proptest::prelude::any::<bool>(),
	) {
		// Nested, so a route filed at the shallower root ranks at the deeper one.
		let roots = [Path::from_static("a/b"), Path::from_static("a/b/c")];
		let mut table = RouteTable::default();
		// A root registered before the routes arrive ranks each as it does; one registered after
		// ranks them all at once.
		if early {
			roots.iter().for_each(|root| table.add_root(root));
		}
		let mut next = 0;
		for (seed, place) in seeds {
			table.insert(rooted_entry(next, seed, place));
			next += 1;
		}
		if !early {
			roots.iter().for_each(|root| table.add_root(root));
		}
		let unregistered = Path::from_static("a");
		let check = |table: &RouteTable| {
			for (root, own) in roots.iter().chain([&unregistered]).flat_map(|root| [(root, false), (root, true)]) {
				// Hiding most routes leaves the front without a visible winner.
				let shown = |entry: &RouteEntry| match hide {
					0 => true,
					4 => entry.id.is_multiple_of(4),
					hide => entry.id % 4 != hide,
				};
				let visible = |entry: &RouteEntry| entry.live() && shown(entry) && (!own || entry.node.is_none());
				let indexed = table.best_at_root(root, own, |entries, entry| {
					visible(entry) && entry.authorizes(root) && !(own && entries.has_legacy_transit() && entries.dominated(entry))
				});
				proptest::prop_assert_eq!(indexed.map(|entry| entry.id), scanned_best_at_root(table, root, own, visible));
			}
			for root in &roots {
				// The root's front is the best of the live routes above it, bounded, never empty
				// while routes are left out, and counts the rest.
				let rooted = table.root.find(root.parts()).and_then(|node| node.rooted.as_ref());
				let rooted = rooted.expect("registered");
				let mut live: Vec<_> = (table.ancestors(root).enumerate())
					.flat_map(|(depth, entries)| entries.iter().map(move |entry| (depth, entry)))
					.filter(|(_, entry)| entry.live())
					.map(|(depth, entry)| (Rooted::key(root, entry), depth))
					.collect();
				live.sort();
				proptest::prop_assert!(rooted.ranked.len() <= Rooted::DEPTH);
				proptest::prop_assert!(!rooted.drained());
				proptest::prop_assert_eq!(rooted.ranked.len() + rooted.unranked, live.len());
				proptest::prop_assert!(rooted.ranked.iter().eq(&live[..rooted.ranked.len()]));
			}
			Ok(())
		};
		check(&table)?;
		for (pick, seed, place) in edits {
			let mut routes: Vec<(Path, u64)> = table.entries().map(|entry| (entry.prefix.clone(), entry.id)).collect();
			let mut pick = pick;
			// Take or change a root's leader, so departures drain its front.
			if pick % 4 == 3 {
				let root = &roots[usize::from(pick / 4 % 2)];
				let front = table.root.find(root.parts()).and_then(|node| node.rooted.as_ref());
				let leader = front.and_then(|rooted| rooted.ranked.first()).map(|((_, _, (.., Reverse(id))), _)| *id);
				routes.retain(|(_, id)| Some(*id) == leader);
				pick = if seed[0] % 2 == 0 { 0 } else { 1 };
			}
			match (pick % 4, routes.get(usize::from(pick) % routes.len().max(1))) {
				(0, Some((prefix, id))) => {
					table.remove(prefix, *id);
				}
				(1, Some((prefix, id))) => {
					let prefix = prefix.clone();
					table.edit(&prefix, *id, |entry| {
						let mut edited = ranked_entry(&prefix, entry.id, seed);
						edited.lane.above = edited.lane.above.min(prefix.parts().count() as u8);
						*entry = edited;
					});
				}
				_ => {
					table.insert(rooted_entry(next, seed, place));
					next += 1;
				}
			}
			check(&table)?;
		}
	}
}

impl RouteTable {
	/// [`Self::best_route`] as a scan of every claim covering `path`, the reference the indexed
	/// ranking must agree with.
	fn best_route_scan(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		only: impl Fn(&RouteEntry) -> bool,
	) -> Option<&RouteEntry> {
		let (above, at) = self.split(path);
		let candidates = (above.iter().copied().chain(at).enumerate())
			.flat_map(|(depth, node)| {
				(node.entries.iter()).map(move |entry| (depth.saturating_sub(usize::from(entry.lane.above)), entry))
			})
			.filter(|(_, entry)| entry.live())
			.filter(|(_, entry)| entry.authorizes(path))
			.filter(|(_, entry)| horizon.admits(entry))
			.filter(|(_, entry)| !excluded.contains(&entry.id))
			.filter(|(_, entry)| only(entry));
		let specificity = candidates.clone().map(|(specific, _)| specific).max()?;
		let tier = (candidates.filter(|(specific, _)| *specific == specificity)).map(|(_, entry)| entry);
		let epochs = Epochs::of(tier.clone());
		let eligible = (tier.filter(|entry| entry.serves(path))).filter(|entry| !epochs.superseded(entry));
		let closest = Closest::of(eligible.clone());
		eligible
			.filter(|entry| !closest.standby(entry))
			.min_by_key(|entry| route_order(path, entry))
	}
}

/// A request resolves through the per-prefix ranking to what a scan of every claim covering
/// its path picks, over seeded tables of stacked, nested, superseded, standby, unavailable,
/// draining, and broadcast routes, through every horizon a node filter makes. Each identity's
/// lite-07 ways claim one prefix, as the ways of a showing do, wherever each is filed.
#[test]
fn a_request_resolves_as_a_scan_of_every_claim_would() {
	const PATHS: [&str; 4] = ["", "src", "src/a", "src/a/b"];
	let mut seed: u64 = 0xbe57_9a7e;
	let mut next = move |below: u64| {
		seed ^= seed << 13;
		seed ^= seed >> 7;
		seed ^= seed << 17;
		seed % below
	};
	let identities: Vec<crate::Identity> = (0..3).map(|i| format!("id{i}").parse().unwrap()).collect();
	let hop = |id: u64| Hop::from(NonZeroU64::new(id).unwrap());
	// The sessions routes are announced through, and the peers a split horizon may exclude.
	let vias = [Hop::UNKNOWN, hop(10), hop(20)];
	let peers = [Hop::UNKNOWN, hop(10), hop(11), hop(20), hop(99)];
	for run in 0..1024 {
		let producer = Config {
			update_hold: Duration::ZERO,
			..Config::from(origin(1))
		}
		.produce();
		let mut held = Vec::new();
		let mut broadcasts = Vec::new();
		let claimed: Vec<u64> = identities.iter().map(|_| next(PATHS.len() as u64)).collect();
		for _ in 0..1 + next(12) {
			let which = next(3) as usize;
			let identity = identities[which].clone();
			let above = next(PATHS.len() as u64 - claimed[which]);
			let mut at = next(PATHS.len() as u64) as usize;
			if next(6) == 0 {
				let options = RouteOptions::default().with_identity(identity, next(3));
				if let Ok(route) = producer.route(PATHS[at], options) {
					broadcasts.push(route);
				}
				continue;
			}
			let relay = 10 + next(3);
			let lane = Lane {
				above: above as u8,
				primary: next(2) == 0,
				turn: next(3),
				exported: next(2) == 0,
				lifecycle: next(2),
				priority: None,
			};
			let mut route = RouteInfo::new()
				.with_identity(identity, next(3))
				.with_hops(hops(&[relay]))
				.with_cost(next(3))
				.with_available(next(4) != 0)
				.with_draining(next(4) == 0)
				.with_via(vias[next(vias.len() as u64) as usize]);
			route = match next(3) {
				0 => route,
				_ => {
					at = (claimed[which] + above) as usize;
					route.with_node(Some(node_id(relay))).with_lane(lane)
				}
			};
			let handle = producer
				.clone()
				.with_link([Link::Peer, Link::Local, Link::Upstream][next(3) as usize]);
			if let Ok(forwarded) = handle.forward(PATHS[at], route) {
				held.push(forwarded);
			}
		}
		let table = producer.shared.read();
		for path in PATHS {
			let path = Path::new(path).unwrap();
			for node in [
				NodeFilter::Any,
				NodeFilter::Own,
				NodeFilter::Route { node: node_id(10) },
			] {
				let horizon = Horizon {
					node,
					..Horizon::default()
				};
				for only in [None, Some(&identities[0])] {
					let filter = |entry: &RouteEntry| only.is_none_or(|identity| entry.identity == *identity);
					let indexed = table
						.routes
						.best_route(&path, horizon, &HashSet::new(), filter)
						.map(|entry| entry.id);
					let scanned = table
						.routes
						.best_route_scan(&path, horizon, &HashSet::new(), filter)
						.map(|entry| entry.id);
					assert_eq!(indexed, scanned, "run {run}, {path:?} through {node:?}, only {only:?}");
				}
				// A request pinned to an identity, or a front sticking to it, reads its routes alone.
				for identity in &identities {
					let indexed = (table.routes)
						.best_of(&path, horizon, &HashSet::new(), identity)
						.map(|entry| entry.id);
					let scanned = (table.routes)
						.best_route_scan(&path, horizon, &HashSet::new(), |entry| entry.identity == *identity)
						.map(|entry| entry.id);
					assert_eq!(
						indexed, scanned,
						"run {run}, {path:?} through {node:?}, pinned to {identity:?}"
					);
				}
			}
			// A split horizon excludes a peer only where some route covering the path passes
			// through it or came from it.
			for peer in peers {
				let horizon = Horizon {
					exclude: Some(peer),
					..Horizon::default()
				};
				let hides = (table.routes.covering(&path)).any(|entry| !entry.visible_to(Some(peer)));
				let excluded = horizon.effective(&table.routes, &path).exclude;
				assert_eq!(
					excluded,
					hides.then_some(peer),
					"run {run}, {path:?} excluding {peer:?}"
				);
			}
		}
		drop(table);
		drop((held, broadcasts));
	}
}

/// A fetched group with no subscription on its track resets `Unroutable` after the table moved
/// while the same route still wins: that move is the news it waits for, so it asks the route
/// again at once, and one reset before a move asks once the table moves. Its track has no
/// subscription whose own loss would re-splice the copy.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetched_group_lost_after_the_table_moved_asks_its_route_again() {
	for after in [true, false] {
		let producer = origin(1).produce();
		let server = producer
			.forward(
				"room",
				RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
			)
			.unwrap();
		let pending = producer.consume().request("room/alice", None);
		let upstream = broadcast::Info::new().produce();
		let old = upstream.create_track("video", crate::track::Info::timed()).unwrap();
		let fills = old.requests();
		queued(&server).await.serve(&upstream);
		let resolved = pending.await.expect("resolves");
		let video = resolved.track("video").unwrap();
		let mut open = old.append_next().unwrap();
		open.write_frame(Frame::new(open.key_time(), b"a".as_ref())).unwrap();
		let mut fetched = video.fetch_group(0, None).await.unwrap();
		assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"a");

		// A worse route for the path: the table moves, and the same route still wins.
		let mut worse = None;
		let mut move_table = || {
			worse = Some(
				producer
					.forward(
						"room",
						RouteInfo::new()
							.with_identity(identity(), 0)
							.with_hops(hops(&[10]))
							.with_cost(5),
					)
					.unwrap(),
			);
		};
		if after {
			move_table();
			for _ in 0..10 {
				kio::clock::sim::yield_now().await;
			}
		}
		open.handle()
			.abort(Error::Stream(crate::StreamError::Unroutable))
			.unwrap();
		// A pending read drives the group's recovery, polled again as its waker fires.
		let mut read = std::pin::pin!(fetched.read_frame());
		assert!((&mut read).now_or_never().is_none());
		if !after {
			for _ in 0..10 {
				kio::clock::sim::yield_now().await;
			}
			assert!((&mut read).now_or_never().is_none(), "no news since the ask");
			assert!(fills.requested_fill_group().now_or_never().is_none(), "nothing asked");
			move_table();
			for _ in 0..10 {
				kio::clock::sim::yield_now().await;
			}
			assert!((&mut read).now_or_never().is_none());
		}
		let request = kio::clock::timeout(Duration::from_secs(1), fills.requested_fill_group())
			.await
			.unwrap_or_else(|_| panic!("after={after}: the fetch asked its route again"))
			.expect("request");
		assert_eq!((request.key(), request.frame_start()), (0, 1));
		// The table moves again while that ask is in flight, which then withdraws too: the
		// move came after the ask, so it asks once more.
		let _worst = producer
			.forward(
				"room",
				RouteInfo::new()
					.with_identity(identity(), 0)
					.with_hops(hops(&[10]))
					.with_cost(6),
			)
			.unwrap();
		for _ in 0..10 {
			kio::clock::sim::yield_now().await;
		}
		assert!((&mut read).now_or_never().is_none());
		request.reject(Error::Stream(crate::StreamError::Unroutable));
		for _ in 0..10 {
			kio::clock::sim::yield_now().await;
		}
		assert!((&mut read).now_or_never().is_none());
		let request = fills
			.requested_fill_group()
			.now_or_never()
			.unwrap_or_else(|| panic!("after={after}: asked again on news during the ask"))
			.expect("request");
		let mut rest = request.accept(None).unwrap().expect("a fresh group");
		rest.write_frame(Frame::new(rest.key_time(), b"b".as_ref())).unwrap();
		rest.finish().unwrap();
		assert_eq!(&read.await.unwrap().unwrap().payload[..], b"b");
		drop((worse, server));
	}
}

/// A fetch its route refuses as `Unroutable` after the table moved while the same route still
/// wins asks that route again at once, as a fetched group it withdrew does; its track has no
/// subscription whose loss would re-splice the copy.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_refused_after_the_table_moved_asks_its_route_again() {
	let producer = origin(1).produce();
	let server = producer
		.forward(
			"room",
			RouteInfo::new().with_identity(identity(), 0).with_hops(hops(&[10])),
		)
		.unwrap();
	let pending = producer.consume().request("room/alice", None);
	let upstream = broadcast::Info::new().produce();
	let old = upstream.create_track("video", crate::track::Info::timed()).unwrap();
	let fills = old.requests();
	queued(&server).await.serve(&upstream);
	let resolved = pending.await.expect("resolves");
	let mut fetching = std::pin::pin!(resolved.track("video").unwrap().fetch_group(0, None));
	for _ in 0..10 {
		assert!((&mut fetching).now_or_never().is_none());
		kio::clock::sim::yield_now().await;
	}
	let first = fills
		.requested_fill_group()
		.now_or_never()
		.expect("the fetch asked the route")
		.expect("request");

	// A worse route for the path: the table moves, and the same route still wins.
	let _worse = producer
		.forward(
			"room",
			RouteInfo::new()
				.with_identity(identity(), 0)
				.with_hops(hops(&[10]))
				.with_cost(5),
		)
		.unwrap();
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	first.reject(Error::Stream(crate::StreamError::Unroutable));
	for _ in 0..10 {
		kio::clock::sim::yield_now().await;
	}
	assert!((&mut fetching).now_or_never().is_none());
	let again = fills
		.requested_fill_group()
		.now_or_never()
		.expect("the fetch asked its route again")
		.expect("request");
	let mut group = again.accept(None).unwrap().expect("a fresh group");
	group.write_frame(Frame::new(group.key_time(), b"a".as_ref())).unwrap();
	group.finish().unwrap();
	let mut fetched = fetching.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"a");
}

/// A claim or broadcast from a handle limited to exact paths serves only those, so a listing
/// through a handle limited to other exact paths never presents it, whether made before or after
/// it, as JS's listing does: a broader claim instead, or nothing.
#[kio::test]
async fn scope_exact_claim_is_not_listed_to_a_reader_limited_to_other_exact_paths() {
	// The handle's exact paths, the prefixes it claims, the reader's paths that the advertisement
	// serves, and others: beneath the advertisement's own exact path, beside it, beneath it while
	// sharing one of the handle's exact paths that it does not reach, sharing a deeper one, or
	// beside it under a name that starts with its own, with a path beneath it so the listing reaches it.
	type Layout = (
		&'static [&'static str],
		&'static [&'static str],
		&'static [&'static str],
		&'static [&'static str],
	);
	let layouts: [Layout; 6] = [
		(&["room"], &["", "room"], &["room"], &["room/y"]),
		(&["room/b", "room/c"], &["room/b"], &["room/b"], &["room/c"]),
		(&["room", "x"], &["room"], &["room"], &["room/y", "x"]),
		(&["room", "room/a/b"], &["", "room"], &["room/a/b"], &["room/y"]),
		(&["room", "room/a/b"], &["room"], &["room"], &["room/a"]),
		(
			&["room/a", "room/ab"],
			&["room/a"],
			&["room/a"],
			&["room/ab", "room/a/x"],
		),
	];
	for (exact, claims, mine, other) in layouts {
		let kinds = claims.iter().map(|prefix| (true, *prefix)).chain([(false, exact[0])]);
		for (claim, at) in kinds {
			for broader in [true, false] {
				for shared in [true, false] {
					for (later, prefixed) in [(true, true), (true, false), (false, true), (false, false)] {
						let producer = origin(1).produce();
						let broad = broader.then(|| producer.claim("", RouteOptions::default()).unwrap());
						// The reader is limited to exact paths, or to the subtrees beneath them.
						let paths = if shared { mine } else { other };
						let reader = match prefixed {
							true => producer.scope("", &scopes(paths)).unwrap(),
							false => producer.scope_exact("", &exact_paths(paths)).unwrap(),
						};
						let handle = producer.scope_exact("", &exact_paths(exact)).unwrap();
						let held_claims = std::cell::RefCell::new(Vec::new());
						let held_routes = std::cell::RefCell::new(Vec::new());
						let advertise = || match claim {
							true => {
								let held = handle.claim(at, RouteOptions::default()).unwrap();
								let identity = held.identity();
								held_claims.borrow_mut().push(held);
								identity
							}
							false => {
								let held = handle.route(at, RouteOptions::default()).unwrap();
								let identity = held.identity();
								held_routes.borrow_mut().push(held);
								identity
							}
						};
						let mut own = (!later).then(advertise);
						let mut listings: Vec<_> = ["", "room"]
							.into_iter()
							.map(|root| {
								(
									root,
									reader
										.consume()
										.scope(root, &Prefixes::all())
										.unwrap()
										.covering()
										.routes(),
								)
							})
							.collect();
						let own = own.get_or_insert_with(advertise).clone();
						// A broadcast serves only its own path; a claim every exact path beneath it.
						let beneath =
							|path: &str, prefix: &str| Path::new(path).unwrap().has_prefix(&Path::new(prefix).unwrap());
						let serves = exact
							.iter()
							.filter(|path| match claim {
								true => beneath(path, at),
								false => **path == at,
							})
							.any(|path| {
								paths
									.iter()
									.any(|asked| if prefixed { beneath(path, asked) } else { path == asked })
							});
						let case = format!(
							"exact {exact:?}, claim {claim} at {at:?}, broader {broader}, reader {paths:?}, prefixed {prefixed}, later {later}"
						);
						for (root, routes) in &mut listings {
							// A claim made here is filed at every exact path it covers and serves only its
							// own path at each filing, so its filing at the root takes the root's row only
							// from a reader that may ask for the root itself.
							let alone = claim;
							let asks_root = paths
								.iter()
								.any(|asked| if prefixed { beneath(root, asked) } else { root == asked });
							let nested = exact.contains(root) && (!alone || asks_root);
							let mut expected: Vec<_> = match (nested, serves) {
								(true, true) => vec![own.clone()],
								(true, false) => broad.iter().map(|claim| claim.identity()).collect(),
								(false, _) => broad
									.iter()
									.map(|claim| claim.identity())
									.chain(serves.then(|| own.clone()))
									.collect(),
							};
							let mut current = std::collections::BTreeMap::new();
							while let Ok(event) = kio::clock::timeout(
								Duration::from_millis(10),
								kio::wait(|waiter| routes.poll_next(waiter)),
							)
							.await
							{
								let event = event.unwrap();
								match event.kind {
									RouteKind::End | RouteKind::Offline => current.remove(&event.announce.prefix),
									_ => current
										.insert(event.announce.prefix.clone(), event.announce.route.identity().clone()),
								};
							}
							let mut shown: Vec<_> = current.into_values().collect();
							// A claim filed at nested exact paths presents at each; count who is shown.
							shown.sort();
							shown.dedup();
							expected.sort();
							assert_eq!(shown, expected, "{case}, root {root:?}");
						}
					}
				}
			}
		}
	}
}

/// A claim from an exact handle that excludes some of its paths serves none of those, so a reader
/// that may ask only for an excluded one is not shown it, whether limited to it by prefix or exactly.
#[kio::test]
async fn scope_exact_claim_is_not_listed_to_a_reader_limited_to_its_excluded_paths() {
	for prefixed in [true, false] {
		let producer = origin(1).produce();
		let handle = producer
			.scope_exact("", &exact_paths(&["room", "room/a"]))
			.unwrap()
			.exclude("room/a")
			.unwrap();
		let _claim = handle.claim("room", RouteOptions::default()).unwrap();
		let reader = match prefixed {
			true => producer.scope("", &scopes(&["room/a"])).unwrap(),
			false => producer.scope_exact("", &exact_paths(&["room/a"])).unwrap(),
		};
		let mut routes = reader
			.consume()
			.scope("", &Prefixes::all())
			.unwrap()
			.covering()
			.routes();
		let shown = kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await;
		assert!(shown.is_err(), "prefixed {prefixed}: {shown:?}");
	}

	// Nor to a listing rooted at an excluded path, beneath where the claim is filed.
	let producer = origin(1).produce();
	let handle = (producer
		.scope_exact("", &exact_paths(&["room", "room/a", "room/b"]))
		.unwrap())
	.exclude("room/a")
	.unwrap();
	let _claim = handle.claim("room", RouteOptions::default()).unwrap();
	let mut routes = producer
		.consume()
		.scope("room/a", &Prefixes::all())
		.unwrap()
		.covering()
		.routes();
	let shown = kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await;
	assert!(shown.is_err(), "rooted at room/a: {shown:?}");
}

/// A claim through exact `room/a/b`, filed there, is not shown to a covering reader limited to
/// exact `room/a` and `room/a/b/c`: the reader reaches `room/a/b` only on the way to `room/a/b/c`,
/// and may not ask for it.
#[kio::test]
async fn scope_exact_claim_is_not_listed_to_a_reader_that_passes_its_path_by() {
	let producer = origin(1).produce();
	let handle = producer.scope_exact("", &exact_paths(&["room/a/b"])).unwrap();
	let _claim = handle.claim("room/a/b", RouteOptions::default()).unwrap();
	let reader = producer
		.scope_exact("", &exact_paths(&["room/a", "room/a/b/c"]))
		.unwrap();
	let mut routes = reader
		.consume()
		.scope("", &Prefixes::all())
		.unwrap()
		.covering()
		.routes();
	let shown = kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await;
	assert!(shown.is_err(), "{shown:?}");
}

/// A listing forgets what it worked out for a claim from an exact handle once the claim is gone,
/// so a claim made and dropped again and again does not pile up in every listing.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_claim_that_leaves_is_forgotten_by_each_listing() {
	let producer = origin(1).produce();
	let handle = producer.scope_exact("", &exact_paths(&["room/a/b"])).unwrap();
	let mut listings: Vec<_> = (0..3)
		.map(|_| {
			producer
				.consume()
				.scope("", &Prefixes::all())
				.unwrap()
				.covering()
				.routes()
		})
		.collect();
	for _ in 0..50 {
		let claim = handle.claim("", RouteOptions::default()).unwrap();
		drop(claim);
	}
	for listing in &mut listings {
		let _ = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| listing.poll_next(waiter))).await;
	}
	let kept: Vec<usize> = producer
		.shared
		.lock()
		.cursors
		.values()
		.map(|cursor| cursor.shared.lock().unwrap().len())
		.collect();
	assert!(kept.iter().all(|&kept| kept <= 1), "{kept:?}");
}

/// A listing keeps what it worked out for each claim from an exact handle apart: of four claims
/// from one handle, it shows a reader the two whose paths the reader may ask for, not the two
/// whose paths it only passes by.
#[kio::test]
async fn scope_exact_listing_tells_claims_of_one_handle_apart() {
	let paths = ["room/p0/a", "room/p1/a", "room/p2/a", "room/p3/a"];
	let layouts = [
		(
			["room/p0/a", "room/p1/a/b", "room/p2/a", "room/p3/a/b"],
			["room/p0/a", "room/p2/a"],
		),
		(
			["room/p0/a/b", "room/p1/a", "room/p2/a/b", "room/p3/a"],
			["room/p1/a", "room/p3/a"],
		),
	];
	for ((mine, shown_to), later) in layouts.into_iter().flat_map(|layout| [(layout, false), (layout, true)]) {
		let producer = origin(1).produce();
		let handle = producer.scope_exact("", &exact_paths(&paths)).unwrap();
		let reader = producer.scope_exact("", &exact_paths(&mine)).unwrap();
		let claim = || -> Vec<_> {
			paths
				.iter()
				.map(|path| handle.claim(*path, RouteOptions::default()).unwrap())
				.collect()
		};
		let early = (!later).then(claim);
		let mut routes = reader
			.consume()
			.scope("", &Prefixes::all())
			.unwrap()
			.covering()
			.routes();
		let _claims = early.unwrap_or_else(claim);
		let mut shown = std::collections::BTreeSet::new();
		// Another claim comes and goes at each claim's path, so the listing asks about it again.
		for flap in [None].into_iter().chain(paths.map(Some)) {
			let other = flap.map(|path| producer.claim(path, RouteOptions::default()).unwrap());
			drop(other);
			while let Ok(event) =
				kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await
			{
				let event = event.unwrap();
				match event.kind {
					RouteKind::End | RouteKind::Offline => shown.remove(&event.announce.prefix.to_string()),
					_ => shown.insert(event.announce.prefix.to_string()),
				};
			}
			let case = format!("reader {mine:?}, listing first {later}, flapped {flap:?}");
			assert_eq!(shown.iter().map(String::as_str).collect::<Vec<_>>(), shown_to, "{case}");
		}
	}
}

/// A listing shows a claim from an exact handle only at a filing that serves a path the reader
/// may ask for, each row once: a filing that serves only its own path is not shown above a
/// reader that may ask only for a path beneath it.
#[kio::test]
async fn scope_exact_listing_shows_a_filing_only_where_it_serves_the_reader() {
	type Case = (
		&'static [&'static str],
		bool,
		&'static [&'static str],
		&'static [&'static str],
	);
	// The reader's paths, whether they are prefixes, and the rows shown at roots "" and `room`.
	let cases: [Case; 3] = [
		(&["room/a/b"], false, &["room/a/b"], &["a/b"]),
		(&["room/a/b"], true, &["room/a/b"], &["a/b"]),
		(&["room", "room/a/b/c"], false, &["room"], &[""]),
	];
	for ((mine, prefixed, at_root, at_room), at) in cases.into_iter().flat_map(|case| [(case, ""), (case, "room")]) {
		for (root, rows) in [("", at_root), ("room", at_room)] {
			for covering in [true, false] {
				let producer = origin(1).produce();
				let handle = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
				let claim = handle.claim(at, RouteOptions::default()).unwrap();
				let reader = match prefixed {
					true => producer.scope("", &scopes(mine)).unwrap(),
					false => producer.scope_exact("", &exact_paths(mine)).unwrap(),
				};
				let consumer = reader.consume().scope(root, &Prefixes::all()).unwrap();
				let mut routes = match covering {
					true => consumer.covering().routes(),
					false => consumer.routes(),
				};
				let mut shown = std::collections::BTreeMap::new();
				while let Ok(event) =
					kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await
				{
					let event = event.unwrap();
					let row = event.announce.prefix.to_string();
					match event.kind {
						RouteKind::End | RouteKind::Offline => shown.remove(&row),
						_ => shown.insert(row, event.announce.route.identity().clone()),
					};
				}
				let expected: std::collections::BTreeMap<_, _> =
					rows.iter().map(|row| (row.to_string(), claim.identity())).collect();
				let case = format!(
					"claim at {at:?}, reader {mine:?}, prefixed {prefixed}, root {root:?}, covering {covering}"
				);
				assert_eq!(shown, expected, "{case}");
			}
		}
	}
}

/// A claim filed at each of its handle's nested exact paths is shown to a reader at the filings
/// whose path the reader may ask for, not at one whose path it only passes by, also when the
/// listing asks about them again.
#[kio::test]
async fn scope_exact_listing_tells_filings_of_one_claim_apart() {
	for later in [false, true] {
		let producer = origin(1).produce();
		let handle = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
		let reader = producer.scope_exact("", &exact_paths(&["room", "room/a/b/c"])).unwrap();
		let early = (!later).then(|| handle.claim("room", RouteOptions::default()).unwrap());
		let mut routes = reader
			.consume()
			.scope("", &Prefixes::all())
			.unwrap()
			.covering()
			.routes();
		let _claim = early.unwrap_or_else(|| handle.claim("room", RouteOptions::default()).unwrap());
		let mut shown = std::collections::BTreeSet::new();
		// Another claim on `room` comes and goes, so the listing asks about each filing again.
		for flap in [false, true] {
			let other = flap.then(|| producer.claim("room", RouteOptions::default()).unwrap());
			drop(other);
			while let Ok(event) =
				kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await
			{
				let event = event.unwrap();
				match event.kind {
					RouteKind::End | RouteKind::Offline => shown.remove(&event.announce.prefix.to_string()),
					_ => shown.insert(event.announce.prefix.to_string()),
				};
			}
			let case = format!("listing first {later}, flapped {flap}");
			assert_eq!(shown.iter().map(String::as_str).collect::<Vec<_>>(), ["room"], "{case}");
		}
	}
}

/// A reader's holes count as outside it: a claim from an exact handle whose paths the reader
/// may ask for only where it excludes them is not shown, made there or a peer's.
#[kio::test]
async fn scope_exact_listing_skips_a_claim_the_reader_excludes() {
	for peer in [false, true] {
		for (mine, prefixed) in [
			(&["room/a/b"][..], false),
			(&["room/a/b"][..], true),
			(&["room/a"][..], true),
		] {
			for covering in [true, false] {
				let producer = origin(1).produce();
				let handle = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
				let _claim = match peer {
					true => Ok(handle.forward("room", RouteInfo::new()).unwrap()),
					false => Err(handle.claim("room", RouteOptions::default()).unwrap()),
				};
				let base = producer.consume();
				let reader = match prefixed {
					true => base.scope("", &scopes(mine)).unwrap(),
					false => base.scope_exact("", &exact_paths(mine)).unwrap(),
				};
				let reader = reader.exclude("room/a/b").unwrap();
				let mut routes = match covering {
					true => reader.covering().routes(),
					false => reader.routes(),
				};
				let mut shown = std::collections::BTreeSet::new();
				while let Ok(event) =
					kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await
				{
					let event = event.unwrap();
					let row = event.announce.prefix.to_string();
					match event.kind {
						RouteKind::End | RouteKind::Offline => shown.remove(&row),
						_ => shown.insert(row),
					};
				}
				let case = format!("peer {peer}, reader {mine:?}, prefixed {prefixed}, covering {covering}");
				assert!(shown.is_empty(), "{case}: {shown:?}");
			}
		}
	}
}

/// A claim from a handle with nested exact paths, made there or a peer's, answers a request
/// through one filing: when the broadcast that served it ends, the claim's other filings do not
/// hand its handler the same path again. A peer's claim on an exact path still serves those
/// beneath it.
#[kio::test]
#[cfg(feature = "async")]
async fn scope_exact_claim_is_asked_once_for_a_nested_path() {
	let layouts: [(&[&'static str], &str, &str); 4] = [
		(&["r", "r/a"], "", "r/a"),
		(&["r", "r/a", "r/a/b", "r/a/b/c", "r/a/b/c/d"], "", "r/a/b/c/d"),
		(&["r", "r/a"], "r", "r/a"),
		(&["r", "r/a", "r/a/b", "r/a/b/c", "r/a/b/c/d"], "r", "r/a/b/c/d"),
	];
	for ((paths, at, asked), peer) in layouts.into_iter().flat_map(|layout| [(layout, false), (layout, true)]) {
		let producer = origin(1).produce();
		let handle = producer.scope_exact("", &exact_paths(paths)).unwrap();
		// A peer's claim is filed at its own path when that is an exact path, else at each beneath.
		let claim = match peer {
			true => handle.forward(at, RouteInfo::new().with_hops(hops(&[10]))).unwrap(),
			false => handle.claim(at, RouteOptions::default()).unwrap(),
		};
		let pending = producer.consume().request(asked, None);
		let request = queued(&claim).await;
		assert_eq!(
			request.path().as_str(),
			asked,
			"exact {paths:?}, claim {at:?}, peer {peer}"
		);
		let broadcast = broadcast::Info::new().produce();
		request.serve(&broadcast);
		let resolved = pending.await.expect("the claim serves the path");
		drop(broadcast);
		drop(resolved);
		let mut again = Vec::new();
		for _ in 0..20 {
			kio::clock::sim::yield_now().await;
			while let Poll::Ready(Some(request)) = claim.poll_requested(&kio::Waiter::noop()) {
				again.push(request.path().as_str().to_owned());
			}
		}
		assert!(
			again.is_empty(),
			"exact {paths:?}, claim {at:?}, peer {peer}: asked again for {again:?}"
		);
	}
}

/// What a peer announces through a handle limited to exact paths is filed at its own path when
/// that is one of them, not also at the exact paths beneath it: the origin cannot tell a
/// broadcast from a claim, and a broadcast serves nothing deeper. A claim made through the
/// handle is filed at each.
#[kio::test]
async fn scope_exact_files_a_peer_announcement_at_its_own_exact_path() {
	for peer in [true, false] {
		let producer = origin(1).produce();
		let handle = producer.scope_exact("", &exact_paths(&["room", "room/a/b"])).unwrap();
		let _held = match peer {
			true => handle.forward("room", RouteInfo::new().with_hops(hops(&[10]))).unwrap(),
			false => handle.claim("room", RouteOptions::default()).unwrap(),
		};
		let mut routes = producer.consume().routes();
		let mut listed = Vec::new();
		while let Ok(event) =
			kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| routes.poll_next(waiter))).await
		{
			listed.push(event.unwrap().announce.prefix.to_string());
		}
		let expected: &[&str] = match peer {
			true => &["room"],
			false => &["room", "room/a/b"],
		};
		assert_eq!(listed, expected, "peer {peer}");
	}
}

#[cfg(feature = "async")]
#[kio::test]
async fn unlisted_selections_keep_their_identity_source_and_bill() {
	let producer = origin(1).produce();
	let source = Path::from_static("tenant/camera");
	let alias = Path::from_static("tenant/replay");
	let path = Path::from_static("replay");
	let first = broadcast::Info::new().produce();
	let second = broadcast::Info::new().produce();
	let _track = first.create_track("video", track::Info::timed()).unwrap();
	let original = Unlisted::new(source.clone(), &first);
	let current = Arc::new(std::sync::Mutex::new(original.clone()));
	let index = current.clone();
	let handler = move |miss: Request<UnlistedClaim>| {
		assert_eq!(miss.path().as_str(), "tenant/replay");
		let entry = index.lock().unwrap();
		assert!(miss.requester().permits(&entry.source));
		assert!(!miss.requester().permits(&Path::from_static("other/camera")));
		miss.serve_unlisted(entry.clone());
	};
	let stats = stats::Registry::new(stats::Config::new().with_tracks(true));
	let session = stats
		.tier(Default::default())
		.session(stats::SessionInfo::new(Path::empty()));
	let consumer = producer
		.scope("tenant", &Prefixes::all())
		.unwrap()
		.consume()
		.with_stats(session.clone())
		.with_unlisted(handler);
	let auth = crate::auth::Link::new(true);
	let mut grant = crate::auth::Grant::default();
	grant.subscribe = scopes(&["camera"]);
	auth.handle().authorize(&crate::auth::Grant::default());
	let mut old = consumer.request_gate(&auth, &path, Some(original.identity()));
	// A request token can provide the first source grant after dispatch.
	auth.handle().authorize(&grant);
	let waiter = &kio::Waiter::noop();
	assert!(matches!(old.poll_select(waiter), Poll::Ready(Ok(()))));
	assert!(old.auth.poll_denied(&kio::Waiter::noop()).is_pending());
	let held = old.selected().unwrap();
	assert_eq!(held.info().path, path);
	let _sub = held.track("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(session.track(&alias, "video").unwrap().egress.subscriptions, 1);
	assert!(session.track(&source, "video").is_none());
	*current.lock().unwrap() = Unlisted::new(source, &second);
	let mut same = consumer.request_gate(&auth, &path, None);
	assert!(matches!(same.poll_select(waiter), Poll::Ready(Ok(()))));
	assert_eq!(same.selected().unwrap().info().identity, held.info().identity);
	let another = crate::auth::Link::new(true);
	another.handle().authorize(&grant);
	let mut fresh = consumer.request_gate(&another, &path, None);
	assert!(matches!(fresh.poll_select(waiter), Poll::Ready(Ok(()))));
	assert_ne!(fresh.selected().unwrap().info().identity, held.info().identity);
	assert_eq!(held.info().identity.as_ref(), Some(original.identity()));
	let mut stale = consumer.request_gate(&another, &path, Some(original.identity()));
	assert!(matches!(stale.poll_select(waiter), Poll::Ready(Err(_))));
	auth.handle().authorize(&crate::auth::Grant::default());
	assert!(old.auth.poll_denied(waiter).is_ready());
	assert!(fresh.auth.poll_denied(waiter).is_pending());
	let mut narrowed = consumer.request_gate(&auth, &path, None);
	assert!(matches!(narrowed.poll_select(waiter), Poll::Ready(Ok(()))));
	assert!(narrowed.auth.poll_denied(waiter).is_ready());

	auth.handle().authorize(&grant);
	let _explicit = producer.route(alias, RouteOptions::default()).unwrap();
	let explicit = consumer.request_gate(&auth, &path, None);
	assert!(!explicit.pending());
	assert!(!explicit.auth.allows());
}

/// A handler's selection opens a stats row only when the request takes it, which it does after
/// its own grant covers the selected source, and a handler's refusal opens none.
#[cfg(feature = "async")]
#[test]
fn an_unlisted_request_counts_only_once_it_is_admitted() {
	let producer = origin(1).produce();
	let source = Path::from_static("camera");
	let claim = producer.claim("camera", RouteOptions::default()).unwrap();
	let served = broadcast::Info::new().produce();
	let answer = Unlisted::new(source, &served);
	let handler = move |miss: Request<UnlistedClaim>| match miss.path().as_str() {
		"alias" => miss.serve_unlisted(answer.clone()),
		_ => miss.reject(Error::Stream(crate::StreamError::Unroutable)),
	};
	let registry = stats::Registry::new(stats::Config::new());
	let consumer = producer
		.consume()
		.with_stats(
			registry
				.tier(stats::Tier::default())
				.session(stats::SessionInfo::new(Path::empty())),
		)
		.with_unlisted(handler);
	let auth = crate::auth::Link::new(true);
	let waiter = &kio::Waiter::noop();
	let none: [&str; 0] = [];

	let mut grant = crate::auth::Grant::default();
	auth.handle().authorize(&grant);
	let mut denied = consumer.request_gate(&auth, &Path::from_static("alias"), None);
	assert!(matches!(denied.poll_select(waiter), Poll::Ready(Ok(()))));
	assert!(denied.auth.poll_denied(waiter).is_ready());
	assert_eq!(stats_rows(&registry), none, "the grant does not cover the source");

	grant.subscribe = scopes(&["camera"]);
	auth.handle().authorize(&grant);
	let mut refused = consumer.request_gate(&auth, &Path::from_static("missing"), None);
	assert!(matches!(refused.poll_select(waiter), Poll::Ready(Err(_))));
	assert_eq!(stats_rows(&registry), none, "the handler refused");

	let mut admitted = consumer.request_gate(&auth, &Path::from_static("alias"), None);
	assert!(matches!(admitted.poll_select(waiter), Poll::Ready(Ok(()))));
	assert!(admitted.auth.poll_denied(waiter).is_pending());
	let _broadcast = admitted.selected().expect("selected");
	assert_eq!(stats_rows(&registry), ["alias"]);
	drop(claim);
}

#[cfg(feature = "async")]
#[test]
fn unlisted_waiters_share_one_claim_until_cancelled_or_closed() {
	let producer = origin(1).produce();
	let claim = Arc::new(std::sync::Mutex::new(None));
	let queue = claim.clone();
	let consumer = producer.consume().with_unlisted(move |request| {
		assert!(queue.lock().unwrap().replace(request).is_none());
	});
	let auth = crate::auth::Link::new(true);
	let path = Path::from_static("alias");
	let request = || consumer.request_gate(&auth, &path, None);
	let waiter = &kio::Waiter::noop();
	let mut first = request();
	let mut second = request();
	assert!(first.poll_select(waiter).is_pending());
	assert!(second.poll_select(waiter).is_pending());
	let take = || claim.lock().unwrap().take().unwrap();
	let pending = take();
	drop(first);
	assert!(pending.poll_unwanted(waiter).is_pending());
	drop(second);
	assert!(pending.poll_unwanted(waiter).is_ready());

	let mut active = request();
	assert!(active.poll_select(waiter).is_pending());
	let a = broadcast::Info::new().produce();
	take().serve_unlisted(Unlisted::new(path.clone(), &a));
	assert!(matches!(active.poll_select(waiter), Poll::Ready(Ok(()))));
	// Dispatch precedes token verification. A broadcast closed during
	// verification must not be selected when that request is admitted.
	let mut replacement = request();
	a.close();
	assert!(replacement.poll_select(waiter).is_pending());
	drop(active);
	let b = broadcast::Info::new().produce();
	take().serve_unlisted(Unlisted::new(path.clone(), &b));
	assert!(matches!(replacement.poll_select(waiter), Poll::Ready(Ok(()))));
	let mut joined = request();
	assert!(matches!(joined.poll_select(waiter), Poll::Ready(Ok(()))));
}

#[cfg(feature = "async")]
#[test]
fn unlisted_refused_pin_does_not_refuse_an_unpinned_waiter() {
	let producer = origin(1).produce();
	let claim = Arc::new(std::sync::Mutex::new(None));
	let queue = claim.clone();
	let consumer = producer.consume().with_unlisted(move |request| {
		assert!(queue.lock().unwrap().replace(request).is_none());
	});
	let auth = crate::auth::Link::new(true);
	let path = Path::from_static("alias");
	let pin = Identity::random();
	let waiter = &kio::Waiter::noop();
	let take = || claim.lock().unwrap().take().unwrap();
	let mut pinned = consumer.request_gate(&auth, &path, Some(&pin));
	let mut current = consumer.request_gate(&auth, &path, None);
	assert!(pinned.poll_select(waiter).is_pending());
	assert!(current.poll_select(waiter).is_pending());
	let old = take();
	assert_eq!(old.requester().identity(), Some(&pin));
	drop(old);
	assert!(current.poll_select(waiter).is_pending());
	assert!(matches!(pinned.poll_select(waiter), Poll::Ready(Err(_))));
	let fresh = take();
	assert!(fresh.requester().identity().is_none());
	let broadcast = broadcast::Info::new().produce();
	fresh.serve_unlisted(Unlisted::new(path.clone(), &broadcast));
	assert!(matches!(current.poll_select(waiter), Poll::Ready(Ok(()))));
	let mut stale = consumer.request_gate(&auth, &path, Some(&pin));
	assert!(matches!(stale.poll_select(waiter), Poll::Ready(Err(_))));
	assert!(claim.lock().unwrap().is_none());
}

/// A demotion replaces the silent identity with the one proven live at its path for unpinned
/// requests and every announce cursor but those feeding this node's own claims, which the route
/// layer forwards unchanged; a request pinned to the identity still resolves it. It holds only
/// while the identity proven live has an available route there, and lifts once either leaves the
/// path.
#[cfg(feature = "async")]
#[kio::test]
async fn a_demotion_replaces_the_silent_identity() {
	let producer = origin(1).produce();
	let path = Path::new("live").unwrap();
	let (silent, live): (Identity, Identity) = ("a".parse().unwrap(), "b".parse().unwrap());
	let _a = (producer.forward("live", RouteInfo::new().with_identity(silent.clone(), 0))).unwrap();
	let b = (producer.forward("live", RouteInfo::new().with_identity(live.clone(), 0).with_cost(5))).unwrap();
	let mut any = producer.consume().routes();
	let mut own = producer.consume().with_node(NodeFilter::Own).routes();
	let mut lookup = producer.consume().path_routes("live").unwrap();
	for cursor in [&mut any, &mut own] {
		assert_eq!(cursor.expect_next_active("live").await.identity(), &silent);
	}
	let started = lookup.next().await.unwrap();
	assert_eq!(
		(started.kind, started.announce.route.identity),
		(RouteKind::Start, Some(silent.clone()))
	);
	let winner = |node: NodeFilter| {
		let table = producer.shared.read();
		let horizon = Horizon {
			node,
			..Horizon::default()
		};
		(table.best_route(&path, horizon, &HashSet::new(), |_| true)).map(|entry| entry.identity.clone())
	};

	producer.shared.lock().demote(&path, silent.clone(), live.clone());
	assert_eq!(winner(NodeFilter::Any), Some(live.clone()));
	assert_eq!(
		winner(NodeFilter::Own),
		Some(silent.clone()),
		"own claims rank as before"
	);
	assert!(
		(producer.shared.read().routes)
			.best_of(&path, Horizon::default(), &HashSet::new(), &silent)
			.is_some(),
		"a pin still resolves the silent identity"
	);
	assert_eq!(any.expect_next_restarted("live").await.identity(), &live);
	let restarted = lookup.next().await.unwrap();
	assert_eq!(
		(restarted.kind, restarted.announce.route.identity),
		(RouteKind::Restart, Some(live.clone()))
	);
	own.assert_next_wait();

	// The live identity's route going unavailable leaves nothing better: the silent one serves.
	b.update(
		RouteInfo::new()
			.with_identity(live.clone(), 0)
			.with_cost(5)
			.with_available(false),
	)
	.unwrap();
	assert_eq!(winner(NodeFilter::Any), Some(silent.clone()));
	b.update(RouteInfo::new().with_identity(live.clone(), 0).with_cost(5))
		.unwrap();
	assert_eq!(winner(NodeFilter::Any), Some(live.clone()));

	// The live identity leaving lifts the demotion for good.
	drop(b);
	assert_eq!(winner(NodeFilter::Any), Some(silent.clone()));
	assert!(producer.shared.read().routes.demoted.is_empty());
}

/// A chain of verdicts, `A` for `B` and `B` for `C`, holds `C` while `B` cannot reach the path:
/// each applies through the furthest replacement down the chain in reach. `B` returning changes
/// nothing, and `B` leaving collapses the chain to `A` for `C`.
#[cfg(feature = "async")]
#[kio::test]
async fn a_chain_of_verdicts_holds_past_an_unreachable_replacement() {
	let producer = origin(1).produce();
	let path = Path::new("live").unwrap();
	let [a, b, c]: [Identity; 3] = ["a", "b", "c"].map(|id| id.parse().unwrap());
	let _a = (producer.forward("live", RouteInfo::new().with_identity(a.clone(), 0))).unwrap();
	let route = |available| (RouteInfo::new().with_identity(b.clone(), 0).with_cost(5)).with_available(available);
	let routed = producer.forward("live", route(true)).unwrap();
	let _c = (producer.forward("live", RouteInfo::new().with_identity(c.clone(), 0).with_cost(9))).unwrap();
	let mut any = producer.consume().routes();
	assert_eq!(any.expect_next_active("live").await.identity(), &a);
	let winner = || {
		let table = producer.shared.read();
		(table.best_route(&path, Horizon::default(), &HashSet::new(), |_| true)).map(|entry| entry.identity.clone())
	};
	producer.shared.lock().demote(&path, a.clone(), b.clone());
	producer.shared.lock().demote(&path, b.clone(), c.clone());
	assert_eq!(winner(), Some(c.clone()));
	assert_eq!(any.expect_next_restarted("live").await.identity(), &c);

	routed.update(route(false)).unwrap();
	assert_eq!(winner(), Some(c.clone()), "B out of reach keeps C");
	routed.update(route(true)).unwrap();
	assert_eq!(winner(), Some(c.clone()));
	drop(routed);
	assert_eq!(winner(), Some(c.clone()), "B leaving keeps C");
	any.assert_next_wait();
}

/// A demotion of an identity proven live in turn lifts it: the two swap.
#[kio::test]
async fn a_demotion_for_a_demoted_identity_lifts_it() {
	let producer = origin(1).produce();
	let path = Path::new("live").unwrap();
	let (a, b): (Identity, Identity) = ("a".parse().unwrap(), "b".parse().unwrap());
	let _a = producer
		.forward("live", RouteInfo::new().with_identity(a.clone(), 0))
		.unwrap();
	let _b = (producer.forward("live", RouteInfo::new().with_identity(b.clone(), 0).with_cost(5))).unwrap();
	let winner = || {
		let table = producer.shared.read();
		(table.best_route(&path, Horizon::default(), &HashSet::new(), |_| true)).map(|entry| entry.identity.clone())
	};
	producer.shared.lock().demote(&path, a.clone(), b.clone());
	assert_eq!(winner(), Some(b.clone()));
	producer.shared.lock().demote(&path, b.clone(), a.clone());
	assert_eq!(winner(), Some(a.clone()));
	assert_eq!(producer.shared.read().routes.demoted[&path].len(), 1);
}
