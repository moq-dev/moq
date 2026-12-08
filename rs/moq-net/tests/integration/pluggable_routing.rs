#![cfg(feature = "async")]

//! Pluggable per-request routing and single-session unannounced `SUBSCRIBE`/`FETCH`.

use std::{
	collections::HashMap,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use moq_net::{
	Client, Error, Identity, NodeId, Path, StreamError, Timescale, Version, broadcast,
	frame::Frame,
	origin,
	routing::{KixelRouter, ResolvedRoute, RouteRequest, RouteWatch, Router, SingleSessionRouter},
	track,
};

use crate::support;
use support::AppendNext as _;
use support::AtStart as _;
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(5);

fn timed() -> track::Info {
	track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(None)
}

fn spawn_origin(config: origin::Config) -> origin::Producer {
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Static unannounced router: serves pre-registered broadcasts by exact path without
/// entering any routes into the origin's table (so zero announcements are sent).
struct StaticRouter {
	routes: HashMap<Path, (broadcast::Consumer, Identity)>,
	calls: AtomicUsize,
}

impl StaticRouter {
	fn new(entries: impl IntoIterator<Item = (&'static str, broadcast::Consumer, Identity)>) -> Arc<Self> {
		let routes = entries
			.into_iter()
			.map(|(path, source, id)| (Path::from_static(path), (source, id)))
			.collect();
		Arc::new(Self {
			routes,
			calls: AtomicUsize::new(0),
		})
	}
}

struct OnceWatch {
	result: Option<Result<Option<ResolvedRoute>, Error>>,
}

impl RouteWatch for OnceWatch {
	fn poll_route(&mut self, _waiter: &kio::Waiter) -> Poll<Result<Option<ResolvedRoute>, Error>> {
		match self.result.take() {
			Some(result) => Poll::Ready(result),
			None => Poll::Pending,
		}
	}
}

impl Router for StaticRouter {
	fn resolve(&self, request: RouteRequest) -> Box<dyn RouteWatch> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		let result = match self.routes.get(&request.path) {
			Some((source, id)) if request.identity.as_ref().is_none_or(|want| want == id) => {
				Ok(Some(ResolvedRoute::new(1, source.clone(), id.clone()).with_local(true)))
			}
			_ => Ok(None),
		};
		Box::new(OnceWatch { result: Some(result) })
	}
}

async fn write_all<S: moq_net::transport::poll::SendStream>(stream: &mut S, mut bytes: &[u8]) {
	while !bytes.is_empty() {
		let n = kio::wait(|w| stream.poll_write(w, bytes)).await.unwrap();
		bytes = &bytes[n..];
	}
}

/// Direct single-session `Session::consume_broadcast` sends `SUBSCRIBE`, `FETCH`, and
/// `TRACKS` without any `PUBLISH_NAMESPACE`/`ANNOUNCE` or `SUBSCRIBE_NAMESPACE`.
#[kio::test]
async fn single_session_direct_subscribe_and_fetch_without_announcements() {
	let versions = [
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
		"moq-lite-06",
		"moq-lite-07",
	];
	for version_str in versions {
		let version: Version = version_str.parse().unwrap();

		// Local broadcast served ONLY through the server's custom router (never announced).
		let broadcast = broadcast::Info::new().produce();
		let live_track = broadcast.create_track("live", timed()).unwrap();
		let history_track = broadcast.create_track("history", timed()).unwrap();
		{
			let mut g0 = history_track.append_next(b"hist-0".to_vec()).unwrap();
			g0.write_frame(Frame::new(g0.at_start(), b"hist-1".to_vec())).unwrap();
			g0.finish().unwrap();
		}
		let _finished = history_track.finish().unwrap();

		let server_router = StaticRouter::new([("live/cam", broadcast.consume(), Identity::random())]);
		let server_origin = spawn_origin(origin::Config::default().with_router(server_router));

		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(server_origin.consume());
		// Single-session mode: client attaches NO subscribe or publish origin at all.
		opts.client_subscribe = None;
		opts.client_publish = None;
		opts.client_discovers_all = false;
		let pair = connect_mock(opts).await;

		// Consume directly by path without any discovery or announcement.
		let remote = pair.client.consume_broadcast("live/cam").expect("direct consume");

		// 1. Live SUBSCRIBE.
		let mut sub = kio::clock::timeout(
			TIMEOUT,
			remote.track("live").unwrap().subscribe(track::Subscription::default()),
		)
		.await
		.expect("subscribe timeout")
		.expect("subscribe ok");
		support::harness::subscribed(&live_track).await;
		let g0 = live_track.append_next(b"live-0".to_vec()).unwrap();
		g0.finish().unwrap();

		let mut group = kio::clock::timeout(TIMEOUT, sub.newest_group())
			.await
			.expect("live group timeout")
			.expect("live group ok")
			.expect("live group present");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.expect("frame timeout")
			.expect("frame ok")
			.expect("frame present");
		assert_eq!(frame.payload.as_ref(), b"live-0", "{version}");

		// 2. Direct FETCH on a finished track (no SUBSCRIBE_NAMESPACE or PUBLISH_NAMESPACE).
		let mut fetched = kio::clock::timeout(TIMEOUT, remote.track("history").unwrap().fetch_group(0, None))
			.await
			.expect("fetch timeout")
			.expect("fetch ok");
		let f0 = fetched.read_frame().await.unwrap().unwrap();
		let f1 = fetched.read_frame().await.unwrap().unwrap();
		assert_eq!(f0.payload.as_ref(), b"hist-0", "{version}");
		assert_eq!(f1.payload.as_ref(), b"hist-1", "{version}");
		assert!(fetched.read_frame().await.unwrap().is_none(), "{version}");

		// 3. Direct TRACKS listing on moq-lite-07.
		if version_str == "moq-lite-07" {
			let mut tracks = remote.tracks().unwrap();
			let mut seen = Vec::new();
			while let Some(event) = kio::clock::timeout(TIMEOUT, tracks.next())
				.await
				.expect("tracks timeout")
				.expect("tracks ok")
			{
				match event {
					broadcast::TracksEvent::Added { name, .. } => seen.push(name.to_string()),
					broadcast::TracksEvent::Synced => break,
					_ => {}
				}
			}
			assert!(seen.contains(&"live".to_string()), "{version}: {seen:?}");
			assert!(seen.contains(&"history".to_string()), "{version}: {seen:?}");
		}

		// Closing the session rejects subsequent consume_broadcast calls.
		pair.client.abort(Error::Stream(StreamError::Cancel));
		let _ = kio::clock::timeout(TIMEOUT, pair.client.closed()).await;
		assert!(
			pair.client.consume_broadcast("live/cam").is_err(),
			"{version}: closed session should reject consume_broadcast"
		);

		drop((sub, remote, pair, server_origin, broadcast));
	}
}

/// `SingleSessionRouter` resolves a broadcast directly over a `moq-transport-22` session
/// against a peer that sends no `PUBLISH_NAMESPACE` and refuses `SUBSCRIBE_NAMESPACE` with
/// `REQUEST_ERROR`.
#[kio::test]
async fn single_session_router_succeeds_when_peer_refuses_subscribe_namespace() {
	let version: Version = "moq-transport-22".parse().unwrap();

	let broadcast = broadcast::Info::new().produce();
	let track = broadcast.create_track("audio", timed()).unwrap();
	let server_router = StaticRouter::new([("studio/main", broadcast.consume(), Identity::random())]);
	let server_origin = spawn_origin(origin::Config::default().with_router(server_router));

	// Server accepts subscriptions under `studio/main` via custom router, while announcing nothing.
	let mut opts = MockConnectOptions::new(version);
	opts.server_publish = Some(server_origin.consume());
	opts.client_subscribe = None;
	opts.client_publish = None;
	opts.client_discovers_all = false;
	let pair = connect_mock(opts).await;

	// Client-side origin backed purely by SingleSessionRouter (zero gossip, zero discovery).
	let client_router = Arc::new(SingleSessionRouter::new(pair.client.clone()));
	let client_origin = spawn_origin(origin::Config::default().with_router(client_router));

	let consumer = client_origin.consume();
	let remote = kio::clock::timeout(TIMEOUT, consumer.request("studio/main", None))
		.await
		.expect("request timeout")
		.expect("single-session router resolves");

	let mut sub = kio::clock::timeout(
		TIMEOUT,
		remote.track("audio").unwrap().subscribe(track::Subscription::default()),
	)
	.await
	.expect("subscribe timeout")
	.expect("subscribe ok");
	support::harness::subscribed(&track).await;
	let g0 = track.append_next(b"pcm-0".to_vec()).unwrap();
	g0.finish().unwrap();

	let mut group = kio::clock::timeout(TIMEOUT, sub.newest_group())
		.await
		.expect("group timeout")
		.expect("group ok")
		.expect("group present");
	let frame = group.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.payload.as_ref(), b"pcm-0");

	// Also verify a raw moq-transport-22 server that explicitly refuses SUBSCRIBE_NAMESPACE
	// with REQUEST_ERROR does not prevent direct consume_broadcast SUBSCRIBE.
	let mut transport_cfg = moq_net::transport::memory::Config::default();
	transport_cfg.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = support::mock::create_mock_session_pair(transport_cfg);

	let client_origin_with_discovery = spawn_origin(origin::Config::default());
	let client = Client::new()
		.with_versions(version.into())
		.with_subscriber(client_origin_with_discovery.clone());
	// Trigger discovery interest so the client actually sends SUBSCRIBE_NAMESPACE.
	let _announce_watch = client_origin_with_discovery.consume().routes();

	let (client_session, client_driver) = client
		.connect(support::harness::now(), client_transport)
		.await
		.expect("connect");
	support::harness::spawn(client_driver);

	// Minimal raw moq-transport-22 peer: sends SETUP, refuses SUBSCRIBE_NAMESPACE (0x50)
	// with REQUEST_ERROR (0x05, code=0x3 NOT_SUPPORTED), and answers SUBSCRIBE (0x03)
	// with SUBSCRIBE_OK (0x04) + one subgroup 0 object.
	let raw_server = kio::clock::sim::spawn(async move {
		use moq_net::transport::poll::{RecvStream as _, SendStream as _, Session as _};
		let s = server_transport;
		// Send server SETUP uni stream: type 0x2F00 (MOQ varint 0xAF 0x00), u16 length 0x0000.
		let mut setup_tx = kio::wait(|w| s.poll_open_uni(w, Default::default())).await.unwrap();
		write_all(&mut setup_tx, &[0xAF, 0x00, 0x00, 0x00]).await;

		let mut refused_ns = false;
		loop {
			let (mut tx, mut rx) = kio::wait(|w| s.poll_accept_bi(w)).await.unwrap();
			let first = kio::wait(|w| {
				rx.poll_lease(w, 1).map(|res| {
					res.map(|lease| {
						let byte = bytes::Buf::chunk(&lease)[0];
						moq_net::transport::poll::Lease::release(lease);
						byte
					})
				})
			})
			.await
			.unwrap();
			if first == 0x50 {
				// SUBSCRIBE_NAMESPACE (0x50) -> refuse with REQUEST_ERROR (0x05):
				// body = error_code(0x03 NOT_SUPPORTED), retry_interval(0x00), reason_len(0x00).
				write_all(&mut tx, &[0x05, 0x00, 0x03, 0x03, 0x00, 0x00]).await;
				let _ = tx.finish();
				refused_ns = true;
			} else if first == 0x03 {
				// SUBSCRIBE (0x03) -> answer with SUBSCRIBE_OK (0x04):
				// draft-22 SUBSCRIBE_OK: track_alias(1), params(0) -> body = [0x01, 0x00]
				write_all(&mut tx, &[0x04, 0x00, 0x02, 0x01, 0x00]).await;
				// Open uni subgroup stream (type 0x50 = 0x10 | FIRST_OBJECT 0x40):
				// header: type(0x50), track_alias(1), group_id(0), publisher_priority(128)
				// object: delta(0), payload_len(5), payload("hello")
				let mut uni = kio::wait(|w| s.poll_open_uni(w, Default::default())).await.unwrap();
				write_all(
					&mut uni,
					&[0x50, 0x01, 0x00, 0x80, 0x00, 0x05, b'h', b'e', b'l', b'l', b'o'],
				)
				.await;
				let _ = uni.finish();
				// Hold streams alive until the client finishes reading.
				let _ = kio::clock::sleep(Duration::from_secs(2)).await;
				drop((tx, rx, setup_tx));
				break;
			}
		}
		assert!(refused_ns, "client sent SUBSCRIBE_NAMESPACE and server refused it");
	});

	let direct = client_session.consume_broadcast("raw/stream").unwrap();
	let mut sub = kio::clock::timeout(
		TIMEOUT,
		direct.track("v").unwrap().subscribe(track::Subscription::default()),
	)
	.await
	.expect("raw sub timeout")
	.expect("raw sub ok");
	let mut group = kio::clock::timeout(TIMEOUT, sub.newest_group())
		.await
		.expect("raw group timeout")
		.expect("raw group ok")
		.expect("raw group present");
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("raw frame timeout")
		.expect("raw frame ok")
		.expect("raw frame present");
	assert_eq!(frame.payload.as_ref(), b"hello");

	drop((
		sub,
		direct,
		client_session,
		raw_server,
		_announce_watch,
		client_origin_with_discovery,
	));
	drop((remote, pair, server_origin, client_origin, broadcast));
}

/// Reactive custom router that switches between upstream sessions on demand (zero gossip).
struct SwitchableRouter {
	current: kio::Producer<Option<ResolvedRoute>>,
	calls: AtomicUsize,
	excluded_peers: Mutex<Vec<NodeId>>,
	seen_requests: Mutex<Vec<RouteRequest>>,
}

impl SwitchableRouter {
	fn new(initial: Option<ResolvedRoute>) -> Arc<Self> {
		Arc::new(Self {
			current: kio::Producer::new(initial),
			calls: AtomicUsize::new(0),
			excluded_peers: Mutex::new(Vec::new()),
			seen_requests: Mutex::new(Vec::new()),
		})
	}

	fn switch(&self, next: Option<ResolvedRoute>) {
		if let Ok(mut slot) = self.current.write() {
			*slot = next;
		}
	}

	fn exclude_peer(&self, peer: NodeId) {
		self.excluded_peers.lock().unwrap().push(peer);
	}
}

struct SwitchableWatch {
	consumer: kio::Consumer<Option<ResolvedRoute>>,
	last_id: Option<Option<u64>>,
	exclude: Option<NodeId>,
	excluded_route_peer: Option<(u64, NodeId)>,
}

impl RouteWatch for SwitchableWatch {
	fn poll_route(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<ResolvedRoute>, Error>> {
		let last = self.last_id;
		let exclude = self.exclude;
		let excluded_route_peer = self.excluded_route_peer;
		let next = ready!(self.consumer.poll(waiter, |cur| {
			let cur = cur
				.as_ref()
				.filter(|r| !excluded_route_peer.is_some_and(|(rid, peer)| rid == r.id && exclude == Some(peer)));
			let cur_id = cur.map(|r| r.id);
			if last == Some(cur_id) {
				Poll::Pending
			} else {
				Poll::Ready(cur.cloned())
			}
		}));
		match next {
			Ok(route) => {
				self.last_id = Some(route.as_ref().map(|r| r.id));
				Poll::Ready(Ok(route))
			}
			Err(_) => Poll::Ready(Ok(None)),
		}
	}
}

impl Router for SwitchableRouter {
	fn excludes_peer(&self, _path: &Path, peer: NodeId) -> bool {
		self.excluded_peers.lock().unwrap().contains(&peer)
	}

	fn resolve(&self, request: RouteRequest) -> Box<dyn RouteWatch> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		let exclude = request.exclude_peer;
		self.seen_requests.lock().unwrap().push(request);
		let excluded_peer = self.excluded_peers.lock().unwrap().first().copied();
		Box::new(SwitchableWatch {
			consumer: self.current.consume(),
			last_id: None,
			exclude,
			excluded_route_peer: excluded_peer.map(|p| (1, p)),
		})
	}
}

/// A custom gossip-free per-request router on a relay fans out 1-to-N to multiple viewers
/// and splices live tracks seamlessly across two upstream `moq-net` sessions within one
/// `Identity` with zero announcements or mesh gossip.
#[kio::test]
async fn custom_gossip_free_router_fanout_and_seamless_failover() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let stream_id = Identity::random();

	// Upstream A and Upstream B: two independent origins serving the same logical stream
	// (same Identity, continuous group keys) via static custom routers (zero announcements).
	let bcast_a = broadcast::Info::new().produce();
	let track_a = bcast_a.create_track("video", timed()).unwrap();
	let up_a_origin = spawn_origin(origin::Config::default().with_router(StaticRouter::new([(
		"live/match",
		bcast_a.consume(),
		stream_id.clone(),
	)])));
	let mut opts_a = MockConnectOptions::new(version);
	opts_a.server_publish = Some(up_a_origin.consume());
	opts_a.client_subscribe = None;
	opts_a.client_discovers_all = false;
	let pair_a = connect_mock(opts_a).await;

	let bcast_b = broadcast::Info::new().produce();
	let track_b = bcast_b.create_track("video", timed()).unwrap();
	let up_b_origin = spawn_origin(origin::Config::default().with_router(StaticRouter::new([(
		"live/match",
		bcast_b.consume(),
		stream_id.clone(),
	)])));
	let mut opts_b = MockConnectOptions::new(version);
	opts_b.server_publish = Some(up_b_origin.consume());
	opts_b.client_subscribe = None;
	opts_b.client_discovers_all = false;
	let pair_b = connect_mock(opts_b).await;

	// Relay origin: gossip-free (`proxy = false`), configured with SwitchableRouter pointing
	// initially at upstream A via direct `Session::consume_broadcast`.
	let source_a = pair_a.client.consume_broadcast("live/match").unwrap();
	let relay_router = SwitchableRouter::new(Some(ResolvedRoute::new(1, source_a, stream_id.clone())));
	let mut relay_cfg = origin::Config::default().with_router(relay_router.clone());
	relay_cfg.proxy = false;
	let relay_origin = spawn_origin(relay_cfg);

	// Two independent viewer sessions connect to the relay with zero discovery.
	let mut v1_opts = MockConnectOptions::new(version);
	v1_opts.server_publish = Some(relay_origin.consume());
	v1_opts.client_subscribe = None;
	v1_opts.client_discovers_all = false;
	let viewer1 = connect_mock(v1_opts).await;

	let mut v2_opts = MockConnectOptions::new(version);
	v2_opts.server_publish = Some(relay_origin.consume());
	v2_opts.client_subscribe = None;
	v2_opts.client_discovers_all = false;
	let viewer2 = connect_mock(v2_opts).await;

	let b1 = viewer1.client.consume_broadcast("live/match").unwrap();
	let b2 = viewer2.client.consume_broadcast("live/match").unwrap();
	let mut sub1 = kio::clock::timeout(
		TIMEOUT,
		b1.track("video").unwrap().subscribe(track::Subscription::default()),
	)
	.await
	.expect("sub1 timeout")
	.expect("sub1 ok");
	let mut sub2 = kio::clock::timeout(
		TIMEOUT,
		b2.track("video").unwrap().subscribe(track::Subscription::default()),
	)
	.await
	.expect("sub2 timeout")
	.expect("sub2 ok");

	support::harness::subscribed(&track_a).await;

	// Both viewers share one cached front -> router was resolved exactly once!
	assert_eq!(
		relay_router.calls.load(Ordering::SeqCst),
		1,
		"two viewers must share one cached custom front (N-to-1 fan-out)"
	);

	// Publish group 0 on upstream A; both viewers receive it.
	let g0_a = track_a.append_next(b"g0-from-a".to_vec()).unwrap();
	g0_a.finish().unwrap();

	for (label, sub) in [("viewer1", &mut sub1), ("viewer2", &mut sub2)] {
		let mut group = kio::clock::timeout(TIMEOUT, sub.newest_group())
			.await
			.expect("g0 timeout")
			.expect("g0 ok")
			.expect("g0 present");
		assert_eq!(group.start, 0, "{label}");
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload.as_ref(), b"g0-from-a", "{label}");
	}

	// Pre-populate group 0 on upstream B too so both share the continuous key space,
	// then switch the custom router to upstream B (new route id = 2, same Identity).
	let g0_b = track_b.append_next(b"g0-from-a".to_vec()).unwrap();
	g0_b.finish().unwrap();

	let source_b = pair_b.client.consume_broadcast("live/match").unwrap();
	relay_router.switch(Some(ResolvedRoute::new(2, source_b, stream_id.clone())));
	support::harness::subscribed(&track_b).await;

	// Publish group 1 on upstream B, then close upstream A: both viewers seamlessly continue!
	let g1_b = track_b.append_next(b"g1-from-b".to_vec()).unwrap();
	g1_b.finish().unwrap();
	pair_a.client.abort(Error::Stream(StreamError::Cancel));

	for (label, sub) in [("viewer1", &mut sub1), ("viewer2", &mut sub2)] {
		let mut group = kio::clock::timeout(TIMEOUT, sub.newest_group())
			.await
			.expect("g1 timeout")
			.expect("g1 ok")
			.expect("g1 present");
		assert_eq!(group.start, 1, "{label}");
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload.as_ref(), b"g1-from-b", "{label}");
	}

	drop((
		sub1,
		sub2,
		b1,
		b2,
		viewer1,
		viewer2,
		pair_a,
		pair_b,
		relay_origin,
		up_a_origin,
		up_b_origin,
		bcast_a,
		bcast_b,
	));
}

/// Custom router refusal errors propagate directly without hanging, `exclude_peer` isolates
/// excluded peers from the shared front, and `KixelRouter` adapts an origin's route table.
#[kio::test]
async fn custom_router_refusal_peer_exclusion_and_kixel_adapter() {
	// 1. Explicit refusal propagates directly.
	struct DenyRouter;
	impl Router for DenyRouter {
		fn resolve(&self, _request: RouteRequest) -> Box<dyn RouteWatch> {
			Box::new(OnceWatch {
				result: Some(Err(Error::Stream(StreamError::Unauthorized))),
			})
		}
	}

	let deny_origin = spawn_origin(origin::Config::default().with_router(Arc::new(DenyRouter)));
	let err = kio::clock::timeout(TIMEOUT, deny_origin.consume().request("secret/room", None))
		.await
		.expect("refusal timeout")
		.err()
		.expect("must fail");
	assert!(
		matches!(err, Error::Stream(StreamError::Unauthorized)),
		"expected Unauthorized, got {err:?}"
	);

	// 2. Peer exclusion: when `excludes_peer` returns true for peer P, a session with
	// peer_node P does not share the unexcluded front and receives `exclude_peer: Some(P)`.
	let version: Version = "moq-lite-07".parse().unwrap();
	let id = Identity::random();
	let bcast = broadcast::Info::new().produce();
	let t = bcast.create_track("t", timed()).unwrap();
	let g0 = t.append_next(b"ok".to_vec()).unwrap();
	g0.finish().unwrap();
	let router = SwitchableRouter::new(Some(ResolvedRoute::new(1, bcast.consume(), id.clone())));
	let origin = spawn_origin(origin::Config::default().with_router(router.clone()));

	// Ordinary viewer succeeds via shared unexcluded front.
	let ok_viewer = kio::clock::timeout(TIMEOUT, origin.consume().request("room", None))
		.await
		.expect("viewer timeout");
	assert!(ok_viewer.is_ok());

	// Peer session whose assigned peer_node is excluded by the router cannot loop onto route 1.
	let mut peer_opts = MockConnectOptions::new(version);
	peer_opts.server_publish = Some(origin.consume());
	peer_opts.client_subscribe = None;
	peer_opts.client_discovers_all = false;
	let peer_pair = connect_mock(peer_opts).await;
	let peer_p = peer_pair.server.peer_node();
	router.exclude_peer(peer_p);

	let peer_bcast = peer_pair.client.consume_broadcast("room").unwrap();
	let peer_res = kio::clock::timeout(
		TIMEOUT,
		peer_bcast.track("t").unwrap().subscribe(track::Subscription::default()),
	)
	.await
	.expect("peer sub timeout");
	let peer_err = peer_res.err();
	assert!(
		matches!(peer_err, Some(Error::Stream(StreamError::Unroutable))),
		"excluded peer must not loop back onto route 1, got {peer_err:?}"
	);
	{
		let reqs = router.seen_requests.lock().unwrap();
		assert_eq!(reqs.len(), 2);
		assert_eq!(reqs[0].exclude_peer, None);
		assert_eq!(reqs[1].exclude_peer, Some(peer_p));
	}

	// 3. KixelRouter adapts an origin backed by route table into the pluggable Router trait.
	let backing = spawn_origin(origin::Config::default());
	let route = backing.route("kixel/demo", origin::RouteOptions::default()).unwrap();
	let ktrack = route.broadcast().create_track("t", timed()).unwrap();
	let kg0 = ktrack.append_next(b"from-kixel".to_vec()).unwrap();
	kg0.finish().unwrap();

	let fronted = spawn_origin(origin::Config::default().with_router(Arc::new(KixelRouter::new(backing.consume()))));
	let resolved = kio::clock::timeout(TIMEOUT, fronted.consume().request("kixel/demo", None))
		.await
		.expect("kixel resolve timeout")
		.expect("kixel resolve ok");
	let mut fg = kio::clock::timeout(TIMEOUT, resolved.track("t").unwrap().fetch_group(0, None))
		.await
		.expect("kixel fetch timeout")
		.expect("kixel fetch ok");
	let frame = fg.read_frame().await.unwrap().unwrap();
	assert_eq!(frame.payload.as_ref(), b"from-kixel");

	drop((
		resolved,
		fronted,
		route,
		backing,
		peer_bcast,
		peer_pair,
		origin,
		deny_origin,
		bcast,
	));
}
