#![cfg(feature = "async")]

//! Consume a named broadcast over a single session without discovery.

use std::time::Duration;

use moq_net::{Client, Error, StreamError, Timescale, Version, broadcast, frame::Frame, origin, track};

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

fn spawn_origin() -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::default());
	support::harness::spawn(driver);
	producer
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

		let server_origin = spawn_origin();
		let route = server_origin.route("live/cam", origin::RouteOptions::hidden()).unwrap();
		let broadcast = route.broadcast();
		let live_track = broadcast.create_track("live", timed()).unwrap();
		let history_track = broadcast.create_track("history", timed()).unwrap();
		{
			let mut g0 = history_track.append_next(b"hist-0".to_vec()).unwrap();
			g0.write_frame(Frame::new(g0.at_start(), b"hist-1".to_vec())).unwrap();
			g0.finish().unwrap();
		}
		let _finished = history_track.finish().unwrap();

		route.announce().unwrap();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(server_origin.consume());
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
		kio::clock::timeout(TIMEOUT, pair.client.closed())
			.await
			.expect("{version}: the aborted session never closed");
		assert!(
			pair.client.consume_broadcast("live/cam").is_err(),
			"{version}: closed session should reject consume_broadcast"
		);
	}
}

/// A publish origin alone must still allow direct reads from the peer.
#[kio::test]
async fn publish_only_session_consumes_directly() {
	for version in [
		"moq-lite-07",
		"moq-lite-06",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let client = spawn_origin();
		let server = spawn_origin();
		let route = server.route("live/cam", Default::default()).unwrap();
		let broadcast = route.broadcast();
		let live = broadcast.create_track("live", timed()).unwrap();
		let mut opts = MockConnectOptions::new(version.parse().unwrap());
		opts.client_publish = Some(client.consume());
		opts.server_publish = Some(server.consume());
		let pair = connect_mock(opts).await;

		let remote = pair.client.consume_broadcast("live/cam").unwrap();
		let mut sub = remote.track("live").unwrap().subscribe(None).await.unwrap();
		support::harness::subscribed(&live).await;
		live.append_next(b"frame".to_vec()).unwrap().finish().unwrap();
		assert_eq!(read_newest(&mut sub).await, b"frame", "{version}");
	}
}

/// Without a subscriber origin the session itself must expire idle history.
#[kio::test]
async fn direct_consume_expires_idle_groups() {
	for version in [
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let server = spawn_origin();
		let route = server.route("live/cam", Default::default()).unwrap();
		let broadcast = route.broadcast();
		let live = broadcast.create_track("live", timed()).unwrap();
		let mut opts = MockConnectOptions::new(version.parse().unwrap());
		opts.server_publish = Some(server.consume());
		let pair = connect_mock(opts).await;
		let remote = pair.client.consume_broadcast("live/cam").unwrap();
		let mut sub = remote.track("live").unwrap().subscribe(None).await.unwrap();
		support::harness::subscribed(&live).await;
		for n in 0..4 {
			live.append_next(vec![n; 1024]).unwrap().finish().unwrap();
			assert_eq!(read_newest(&mut sub).await, vec![n; 1024], "{version}");
		}
		let pool = &remote.info().pool;
		assert!(pool.used() > pool.pinned(), "{version}");
		kio::clock::sleep(moq_net::cache::DEFAULT_EXPIRY * 2 + Duration::from_secs(2)).await;
		// The live edge stays, but a moq-lite-07 copy reflies, so its edge is not counted as
		// pinned: billing it is https://github.com/moq-dev/moq/issues/11122.
		let edge = if version == "moq-lite-07" { 1024 } else { 0 };
		assert_eq!(pool.used(), pool.pinned() + edge, "{version}");
	}
}

/// A raw moq-transport-22 peer refuses SUBSCRIBE_NAMESPACE but serves a named track.
#[kio::test]
async fn direct_subscribe_when_peer_refuses_subscribe_namespace() {
	let version: Version = "moq-transport-22".parse().unwrap();
	let mut transport_cfg = moq_net::transport::memory::Config::default();
	transport_cfg.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = support::mock::create_mock_session_pair(transport_cfg);

	let client_origin = spawn_origin();
	let client = Client::new()
		.with_versions(version.into())
		.with_subscriber(client_origin.clone());
	// Trigger discovery interest so the client actually sends SUBSCRIBE_NAMESPACE.
	let _announce_watch = client_origin.consume().routes();

	let (client_session, client_driver) = client
		.connect(support::harness::now(), client_transport)
		.await
		.expect("connect");
	support::harness::spawn(client_driver);

	use moq_net::transport::poll::{RecvStream as _, SendStream as _, Session as _};
	let s = server_transport;
	let mut setup = kio::wait(|w| s.poll_open_uni(w, Default::default())).await.unwrap();
	// SETUP (0x2F00) with an empty body.
	write_all(&mut setup, &[0xAF, 0x00, 0x00, 0x00]).await;

	let accept = async |expected| {
		let (tx, mut rx) = kio::wait(|w| s.poll_accept_bi(w)).await.unwrap();
		let first = kio::wait(|w| rx.poll_read_chunk(w, 1)).await.unwrap().unwrap();
		assert_eq!(first[0], expected);
		(tx, rx)
	};
	// Refuse SUBSCRIBE_NAMESPACE with REQUEST_ERROR (NOT_SUPPORTED).
	let (mut namespace, _request) = kio::clock::timeout(TIMEOUT, accept(0x50)).await.unwrap();
	write_all(&mut namespace, &[0x05, 0x00, 0x03, 0x03, 0x00, 0x00]).await;
	namespace.finish().unwrap();

	let serve = async {
		let (mut tx, rx) = accept(0x03).await;
		// SUBSCRIBE_OK with track alias 1 and no parameters.
		write_all(&mut tx, &[0x04, 0x00, 0x02, 0x01, 0x00]).await;
		// Subgroup for alias 1, group 0, priority 128, object 0.
		let mut uni = kio::wait(|w| s.poll_open_uni(w, Default::default())).await.unwrap();
		write_all(
			&mut uni,
			&[0x50, 0x01, 0x00, 0x80, 0x00, 0x05, b'h', b'e', b'l', b'l', b'o'],
		)
		.await;
		uni.finish().unwrap();
		// Keep the subscription open until the client has read the object.
		(tx, rx)
	};
	let read = async {
		let direct = client_session.consume_broadcast("raw/stream").unwrap();
		let mut sub = direct.track("v").unwrap().subscribe(None).await.unwrap();
		let mut group = sub.newest_group().await.unwrap().unwrap();
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload.as_ref(), b"hello");
	};
	kio::clock::timeout(TIMEOUT, futures::future::join(serve, read))
		.await
		.unwrap();
}

async fn read_newest(sub: &mut track::Subscriber) -> Vec<u8> {
	let mut group = kio::clock::timeout(TIMEOUT, sub.newest_group())
		.await
		.expect("group timeout")
		.expect("group ok")
		.expect("group present");
	group.read_frame().await.unwrap().unwrap().payload.to_vec()
}

/// Repeat direct consumes of one path share a broadcast, so their tracks share one
/// subscription (and lite-05/06 datagram routing).
#[kio::test]
async fn direct_consumes_share_one_broadcast_per_path() {
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22"] {
		let version: Version = version.parse().unwrap();
		let server_origin = spawn_origin();
		let route = server_origin.route("live/cam", origin::RouteOptions::hidden()).unwrap();
		let broadcast = route.broadcast();
		let live = broadcast.create_track("live", timed()).unwrap();
		route.announce().unwrap();
		let mut opts = MockConnectOptions::new(version);
		opts.server_publish = Some(server_origin.consume());
		let pair = connect_mock(opts).await;

		let first = pair.client.consume_broadcast("live/cam").unwrap();
		let second = pair.client.consume_broadcast("live/cam").unwrap();
		assert!(first.is_clone(&second), "{version}");

		let mut sub1 = kio::clock::timeout(
			TIMEOUT,
			first.track("live").unwrap().subscribe(track::Subscription::default()),
		)
		.await
		.expect("sub1 timeout")
		.expect("sub1 ok");
		let mut sub2 = kio::clock::timeout(
			TIMEOUT,
			second.track("live").unwrap().subscribe(track::Subscription::default()),
		)
		.await
		.expect("sub2 timeout")
		.expect("sub2 ok");
		support::harness::subscribed(&live).await;
		live.append_next(b"g0".to_vec()).unwrap().finish().unwrap();
		assert_eq!(read_newest(&mut sub1).await, b"g0", "{version}");
		assert_eq!(read_newest(&mut sub2).await, b"g0", "{version}");
	}
}

/// An alias can change recordings between viewers, never between overlapping reads.
#[kio::test]
async fn unlisted_selection_lasts_for_one_sessions_active_reads() {
	use moq_net::{Path, Prefix, auth::Grant};
	use std::sync::{Arc, Mutex};

	async fn next(sub: &mut track::Subscriber) -> Vec<u8> {
		let mut group = sub.recv_group().await.unwrap().unwrap();
		group.read_frame().await.unwrap().unwrap().payload.to_vec()
	}

	for &version in Version::ALL {
		let recording = |payload: u8| {
			let broadcast = broadcast::Info::new().produce();
			let tracks = ["catalog", "audio", "history"].map(|name| {
				let track = broadcast.create_track(name, timed()).unwrap();
				track.append_next(vec![payload]).unwrap().finish().unwrap();
				if name == "history" {
					track.append_next(b"edge".to_vec()).unwrap().finish().unwrap();
				}
				track
			});
			(broadcast, tracks)
		};
		let (a, [mut catalog, mut audio, _history]) = recording(b'A');
		let (b, other) = recording(b'B');
		let current = Arc::new(Mutex::new(origin::Unlisted::new(Path::from_static("source/a"), &a)));
		let server = spawn_origin();
		let index = current.clone();
		let serving = server.consume().with_unlisted(move |request| {
			assert_eq!(request.path().as_str(), "alias");
			request.serve_unlisted(index.lock().unwrap().clone());
		});
		let connect = async || {
			let mut opts = MockConnectOptions::new(version);
			// Reopen before the old streams' FIN acknowledgements arrive.
			opts.latency = Duration::from_millis(10);
			opts.server_publish = Some(serving.clone());
			connect_mock(opts).await
		};
		let first = connect().await;
		let second = connect().await;
		let direct = first.client.consume_broadcast("alias").unwrap();
		let mut listing = direct.track("catalog").unwrap().subscribe(None).await.unwrap();
		assert_eq!(next(&mut listing).await, b"A", "{version}");
		assert!(catalog.subscription_changed().await.unwrap().is_some());

		*current.lock().unwrap() = origin::Unlisted::new(Path::from_static("source/b"), &b);
		let mut media = direct.track("audio").unwrap().subscribe(None).await.unwrap();
		assert_eq!(next(&mut media).await, b"A", "{version}");
		assert!(audio.subscription_changed().await.unwrap().is_some());
		// Before lite-05 a client can only read what its live subscription delivers.
		if !matches!(
			version.as_str(),
			"moq-lite-01" | "moq-lite-02" | "moq-lite-03" | "moq-lite-04"
		) {
			let mut past = direct.track("history").unwrap().fetch_group(0, None).await.unwrap();
			assert_eq!(
				past.read_frame().await.unwrap().unwrap().payload.as_ref(),
				b"A",
				"{version}"
			);
			assert!(past.read_frame().await.unwrap().is_none());
		}
		let fresh = second.client.consume_broadcast("alias").unwrap();
		let mut independent = fresh.track("catalog").unwrap().subscribe(None).await.unwrap();
		assert_eq!(next(&mut independent).await, b"B", "{version}");
		assert!(
			serving
				.clone()
				.with_hidden(true)
				.routes()
				.poll_next(&kio::Waiter::noop())
				.is_pending()
		);

		drop((listing, media, direct));
		while catalog.subscription_changed().await.unwrap().is_some() {}
		while audio.subscription_changed().await.unwrap().is_some() {}
		let reopened = first.client.consume_broadcast("alias").unwrap();
		let mut sub = reopened.track("catalog").unwrap().subscribe(None).await.unwrap();
		assert_eq!(next(&mut sub).await, b"B", "{version}");

		// The alias remains allowed, but the selected source no longer is.
		let mut grant = Grant::default();
		grant.subscribe = [Prefix::try_from("alias").unwrap()].into_iter().collect();
		first.server.auth().authorize(&grant);
		assert!(sub.recv_group().await.is_err(), "{version}");
		// Older drafts can return a subscriber before the peer refuses it.
		let audio = reopened.track("audio").unwrap();
		let read = async { audio.subscribe(None).await?.recv_group().await };
		assert!(read.await.is_err(), "{version}");
		other[0].append_next(b"still live".to_vec()).unwrap().finish().unwrap();
		assert_eq!(next(&mut independent).await, b"still live", "{version}");
	}
}

#[kio::test]
async fn selected_sessions_share_and_resume() {
	use std::sync::{Arc, Mutex};
	enum Switch {
		Live,
		Closed,
		StaleDirectory,
	}
	for version in ["moq-lite-07", "moq-lite-06", "moq-transport-22"] {
		for switch in [Switch::Live, Switch::Closed, Switch::StaleDirectory] {
			let id = moq_net::Identity::random();
			let mut replicas = Vec::new();
			for _ in 0..2 {
				let publisher = spawn_origin();
				let route = publisher
					.route("cam", origin::RouteOptions::hidden().with_identity(id.clone(), 0))
					.unwrap();
				let live = route.broadcast().create_track("live", timed()).unwrap();
				route.announce().unwrap();
				let mut opts = MockConnectOptions::new(version.parse().unwrap());
				opts.server_publish = Some(publisher.consume());
				opts.client_subscribe = None;
				opts.client_discovers_all = false;
				let pair = connect_mock(opts).await;
				replicas.push((publisher, route, live, pair));
			}
			let next = Arc::new(Mutex::new(replicas[0].3.client.clone()));
			let choice = next.clone();
			let calls = kio::Queue::new();
			let lookups = calls.clone();
			let expected = id.clone();
			let mut config = origin::Config::default();
			config.proxy = true;
			config.resolver = Some(origin::Resolver::new(move |request| {
				if !request.local() {
					assert!(request.exclude().is_none());
					lookups.try_push(request.identity().cloned()).unwrap();
				}
				assert_eq!(request.path().as_str(), "cam");
				request.forward(&choice.lock().unwrap(), moq_net::Path::from_static("cam"), id.clone());
			}));
			let (relay, driver) = origin::Producer::new(config);
			support::harness::spawn(driver);
			let reader = relay.consume();
			assert!(reader.clone().local().request("cam", None).await.is_err());
			let mut viewers = Vec::new();
			for _ in 0..2 {
				let mut opts = MockConnectOptions::new(version.parse().unwrap());
				opts.server_publish = Some(reader.clone());
				viewers.push(connect_mock(opts).await);
			}
			let a = viewers[0].client.consume_broadcast("cam").unwrap();
			let b = viewers[1].client.consume_broadcast("cam").unwrap();
			let mut first = a
				.track("live")
				.unwrap()
				.subscribe(track::Subscription::default())
				.await
				.unwrap();
			let mut second = b
				.track("live")
				.unwrap()
				.subscribe(track::Subscription::default())
				.await
				.unwrap();
			support::harness::subscribed(&replicas[0].2).await;
			for (_, _, live, _) in &replicas {
				live.append_next(b"before".to_vec()).unwrap().finish().unwrap();
			}
			assert_eq!(read_newest(&mut first).await, b"before");
			assert_eq!(read_newest(&mut second).await, b"before");
			assert_eq!(calls.try_pop().unwrap(), Some(None));
			assert_eq!(calls.try_pop().unwrap(), None);
			let disconnect = || {
				replicas[0]
					.3
					.client
					.abort(Error::Session(moq_net::SessionError::Cancel))
			};
			if matches!(switch, Switch::StaleDirectory) {
				let held = reader.request("cam", None).await.unwrap();
				// The front can see the close before the directory removes the session.
				disconnect();
				assert_eq!(calls.pop().await.unwrap().as_ref(), Some(&expected));
				assert_eq!(calls.try_pop().unwrap(), None);
				assert!(!held.is_closed());
			}
			*next.lock().unwrap() = replicas[1].3.client.clone();
			match switch {
				Switch::Closed => disconnect(),
				Switch::Live | Switch::StaleDirectory => relay.reroute("cam").unwrap(),
			}
			support::harness::subscribed(&replicas[1].2).await;
			replicas[1].2.append_next(b"after".to_vec()).unwrap().finish().unwrap();
			assert_eq!(read_newest(&mut first).await, b"after");
			assert_eq!(read_newest(&mut second).await, b"after");
			assert_eq!(calls.try_pop().unwrap(), Some(Some(expected)));
			assert_eq!(calls.try_pop().unwrap(), None);
		}
	}
}

#[kio::test]
async fn resolver_misses_are_private_and_pinned() {
	let source = broadcast::Info::new().produce();
	let id = moq_net::Identity::random();
	let local = source.consume();
	let selection = id.clone();
	let mut config = origin::Config::default();
	config.standby = true;
	let calls = std::sync::atomic::AtomicUsize::new(0);
	config.resolver = Some(origin::Resolver::new(move |request| {
		if request.identity().is_none_or(|pin| *pin == selection) && request.path().as_str() == "cam" {
			assert_eq!(calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed), 0);
		}
		if request.path().as_str() == "cam" {
			request.serve_local(&local, selection.clone());
		} else {
			request.reject(Error::Stream(StreamError::NotFound));
		}
	}));
	let (relay, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	let consumer = relay.consume().local();
	let mut announcements = consumer.clone().with_hidden(true).announced();
	let mut following = consumer.follow("cam", None).unwrap();
	let held = following.available().await.unwrap().unwrap();
	assert_eq!(held.info().identity.as_ref(), Some(&id));
	assert!(consumer.request("cam", moq_net::Identity::random()).await.is_err());
	assert!(matches!(
		consumer.request("absent", None).await,
		Err(Error::Stream(StreamError::NotFound))
	));
	assert!(announcements.try_next().is_none());
	let explicit = relay.route("cam", origin::RouteOptions::default()).unwrap();
	let routed = consumer.request("cam", None).await.unwrap();
	assert_eq!(routed.info().identity, Some(explicit.identity()));
	assert_ne!(routed.info().identity, held.info().identity);
}

#[kio::test]
async fn resolver_serves_unannounced_wire_requests() {
	use moq_net::{Timestamp, datagram};
	for version in ["moq-lite-07", "moq-lite-06", "moq-transport-22"] {
		let upstream = spawn_origin();
		let route = upstream.route("cam", origin::RouteOptions::default()).unwrap();
		let live = route.broadcast();
		let history = live.create_track("history", timed()).unwrap();
		history.append_next(b"frame".to_vec()).unwrap().finish().unwrap();
		let _finished = history.finish().unwrap();
		let mut packets = live.create_datagrams("events", datagram::Info::default()).unwrap();
		let mut opts = MockConnectOptions::new(version.parse().unwrap());
		opts.server_publish = Some(upstream.consume());
		opts.client_subscribe = None;
		opts.client_discovers_all = false;
		let pair = connect_mock(opts).await;
		let selected = pair.client.clone();
		let id = route.identity();
		let mut config = origin::Config::default();
		config.proxy = true;
		config.resolver = Some(origin::Resolver::new(move |request| {
			assert!(request.exclude().is_none());
			request.forward(&selected, moq_net::Path::from_static("cam"), id.clone());
		}));
		let (relay, driver) = origin::Producer::new(config);
		support::harness::spawn(driver);
		let mut opts = MockConnectOptions::new(version.parse().unwrap());
		opts.server_publish = Some(relay.consume());
		let viewer = connect_mock(opts).await;
		let remote = viewer.client.consume_broadcast("cam").unwrap();
		let mut group = remote.track("history").unwrap().fetch_group(0, None).await.unwrap();
		assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"frame");
		if version != "moq-lite-07" {
			// Only lite-07 supports inventory and datagram tracks.
			continue;
		}
		let mut listing = remote.tracks().unwrap();
		let mut found = false;
		while let Some(event) = listing.next().await.unwrap() {
			match event {
				broadcast::TracksEvent::Added { name, .. } if name.as_ref() == "history" => found = true,
				broadcast::TracksEvent::Synced => break,
				_ => {}
			}
		}
		assert!(found);

		let mut events = remote.datagrams("events").unwrap();
		events.info().await.unwrap();
		packets
			.write(datagram::Datagram::new(Timestamp::unscaled(0), &b"packet"[..]))
			.unwrap();
		assert_eq!(&events.recv().await.unwrap().unwrap().payload[..], b"packet");
	}
}

#[kio::test]
async fn resolver_cannot_forward_to_ingress() {
	use std::sync::{Arc, OnceLock};
	for version in ["moq-lite-07", "moq-lite-06", "moq-transport-22"] {
		for link in [origin::Link::Local, origin::Link::Peer, origin::Link::Upstream] {
			let publisher = spawn_origin();
			let id = moq_net::Identity::random();
			let route = publisher
				.route("echo", origin::RouteOptions::default().with_identity(id.clone(), 0))
				.unwrap();
			let _track = route.broadcast().create_track("live", timed()).unwrap();
			let ingress = Arc::new(OnceLock::<moq_net::Session>::new());
			let selected = ingress.clone();
			let mut config = origin::Config::default();
			config.resolver = Some(origin::Resolver::new(move |request| {
				assert_eq!(request.upstream(), link == origin::Link::Upstream);
				assert_eq!(request.exclude().is_some(), link != origin::Link::Local);
				request.forward(selected.get().unwrap(), moq_net::Path::from_static("echo"), id.clone());
			}));
			let (relay, driver) = origin::Producer::new(config);
			support::harness::spawn(driver);

			let mut opts = MockConnectOptions::new(version.parse().unwrap());
			opts.server_publish = Some(relay.clone().with_link(link).consume());
			opts.client_publish = Some(publisher.consume());
			let pair = connect_mock(opts).await;
			// A second connection from the same declared peer must also be excluded.
			let other = if link == origin::Link::Peer && version != "moq-lite-07" {
				let mut opts = MockConnectOptions::new(version.parse().unwrap());
				opts.client_publish = Some(publisher.consume());
				Some(connect_mock(opts).await)
			} else {
				None
			};
			ingress.set(other.as_ref().unwrap_or(&pair).server.clone()).unwrap();
			let remote = pair.client.consume_broadcast("cam").unwrap();
			assert!(
				remote
					.track("live")
					.unwrap()
					.subscribe(track::Subscription::default())
					.await
					.is_err()
			);
			pair.client.abort(Error::Session(moq_net::SessionError::Cancel));
		}
	}
}

#[test]
fn resolver_waits_for_a_real_change() {
	use std::sync::{Arc, Mutex};
	let pending = Arc::new(Mutex::new(Vec::new()));
	let queue = pending.clone();
	let mut config = origin::Config::default();
	config.standby = true;
	config.resolver = Some(origin::Resolver::new(move |request| {
		queue.lock().unwrap().push(request)
	}));
	let (relay, mut driver) = origin::Producer::new(config);
	let waiter = kio::Waiter::noop();
	let mut drive = || driver.poll(moq_net::clock::Instant::ZERO, &waiter).unwrap();
	let mut lookup = relay.consume().local().request("site/cam", None).into_inner();
	drive();
	let id = moq_net::Identity::random();
	let source = broadcast::Info::new().produce();
	pending.lock().unwrap().pop().unwrap().serve_local(&source, id.clone());
	drive();
	let std::task::Poll::Ready(Ok(held)) = lookup.poll_ok(&waiter) else {
		panic!("expected the local source")
	};
	let peer = relay.clone().with_link(origin::Link::Peer);
	let ancestor = peer.route("site", origin::RouteOptions::default()).unwrap();
	drive();
	let hidden = peer.route("site/cam", origin::RouteOptions::default()).unwrap();
	drive();
	assert!(!held.is_closed());
	assert!(pending.lock().unwrap().is_empty());
	drop((ancestor, hidden));
	relay.reroute("site/cam").unwrap();
	drive();
	let replacement = pending.lock().unwrap().pop().unwrap();
	source.close();
	drive();
	assert!(replacement.poll_unwanted(&waiter).is_pending());
	assert!(pending.lock().unwrap().is_empty());
	let next = broadcast::Info::new().produce();
	replacement.serve_local(&next, id.clone());
	drive();
	let explicit = relay
		.route("site/cam", origin::RouteOptions::default().with_identity(id.clone(), 0))
		.unwrap();
	drive();
	explicit.withdraw();
	drive();
	let resumed = pending.lock().unwrap().pop().unwrap();
	assert_eq!(resumed.identity(), Some(&id));
	resumed.serve_local(&next, id);
	drive();
	assert!(!held.is_closed());
}
