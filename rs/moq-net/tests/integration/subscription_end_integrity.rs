#![cfg(feature = "async")]

//! A subscription ends cleanly only when every group in its range has been accounted
//! for; a session closing with a group still in flight ends it with an error.
//!
//! moq-lite, Subscribe: "The publisher closes the stream (FIN) only once every group
//! from start to end has been accounted for, either via a Group Stream (completed or
//! reset) or a SUBSCRIBE_DROP message." And Routing: "when the serving session ends,
//! in-flight subscriptions end with it (a reset)". So `recv_group()` may return
//! `Ok(None)` only after that FIN; any other ending is an error.
//!
//! The publisher opens the final group and writes its first frame (the group stream
//! opens), finishes the track (SUBSCRIBE_END goes out), then writes the rest, finishes
//! the group and disconnects with no await in between, so the final group's tail and
//! its FIN never leave. The close lands before the subscriber reads on. The subscriber
//! must then either see every frame or end with an error; it must not end `Ok(None)`
//! short of the final group.
//!
//! Deterministic: paused time, single-threaded runtime, and every "let the session
//! send" step is an idle-advance rather than a race.

use crate::support;
use support::AppendNext;
use support::AtStart;

use std::time::Duration;

use moq_net::Version;
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

const TIMEOUT: Duration = Duration::from_secs(10);
const HEAD: [&[u8]; 2] = [b"head-a", b"head-b"];
const TAIL: [&[u8]; 2] = [b"tail-a", b"tail-b"];

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Let the drivers run until nothing is runnable: under paused time an idle runtime
/// auto-advances the clock, so this returns once every queued write has been sent.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

fn expected() -> Vec<Vec<u8>> {
	HEAD.iter().chain(TAIL.iter()).map(|p| p.to_vec()).collect()
}

/// Publish a two-group track over one mock session, cut the publisher's session with the
/// final group half sent (or keep it up), and return what the subscriber read: the frame
/// payloads and the error it ended with, if any.
async fn round(drop_session: bool) -> (Vec<Vec<u8>>, Option<moq_net::Error>) {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();

	let subscriber = produce_origin(2);
	let mut options = MockConnectOptions::new("moq-lite-05".parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(subscriber.clone());
	let MockPair { client, server, .. } = connect_mock(options).await;

	let consumer = subscriber.consume();
	let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();

	// The publisher only learns of a subscription once the subscriber polls it, so the
	// reader runs concurrently. It reports the head group drained, then waits to be told
	// to read on, so the final group is still unread when the session goes away.
	let (drained_tx, drained_rx) = futures::channel::oneshot::channel();
	let (go_tx, go_rx) = futures::channel::oneshot::channel::<()>();

	let reader = kio::clock::sim::spawn(async move {
		let subscription = moq_net::track::Subscription::default().with_ranges([support::keys(0..)]);
		let mut sub = remote
			.track("video")
			.unwrap()
			.subscribe(subscription)
			.await
			.expect("subscribe");
		let mut got = Vec::new();
		let mut drained = Some(drained_tx);
		let mut go = Some(go_rx);
		loop {
			let mut group = match sub.recv_group().await {
				Ok(Some(group)) => group,
				Ok(None) => return (got, None),
				Err(err) => return (got, Some(err)),
			};
			loop {
				match group.read_frame().await {
					Ok(Some(frame)) => got.push(frame.payload.to_vec()),
					Ok(None) => break,
					Err(err) => return (got, Some(err)),
				}
			}
			if let Some(tx) = drained.take() {
				let _ = tx.send(());
				let _ = go.take().unwrap().await;
			}
		}
	});

	kio::clock::timeout(TIMEOUT, crate::support::wanted(track.demand()))
		.await
		.expect("no subscriber appeared")
		.unwrap();

	let mut head = track.append_next().unwrap();
	for payload in HEAD {
		head.write_frame(head.at_start(), payload).unwrap();
	}
	head.finish().unwrap();
	kio::clock::timeout(TIMEOUT, drained_rx)
		.await
		.expect("the head group never arrived")
		.expect("reader gone");

	// The final group opens and its first frame is sent, then the track's end is
	// declared: SUBSCRIBE_END reaches the subscriber with the group still open, as it
	// does whenever a finish races a group still in flight.
	let mut tail = track.append_next().unwrap();
	tail.write_frame(tail.at_start(), TAIL[0]).unwrap();
	let track = track.finish().unwrap();
	settle().await;

	// The rest of the group, its clean end, and the disconnect happen with no await in
	// between, so the session has sent none of it when it closes.
	tail.write_frame(tail.at_start(), TAIL[1]).unwrap();
	tail.finish().unwrap();
	drop(track);
	let server = if drop_session {
		drop(server);
		None
	} else {
		Some(server)
	};

	// The close lands before the subscriber reads on, as it does for a subscriber that is
	// merely slower than the network.
	settle().await;
	let _ = go_tx.send(());
	let result = kio::clock::timeout(TIMEOUT, reader)
		.await
		.expect("the subscription never ended")
		.expect("reader panicked");
	drop((client, server, broadcast, publisher, subscriber));
	result
}

/// The session closes with the final group in flight: the subscription ends with an
/// error, or delivers every frame.
#[kio::test]
async fn a_subscription_cut_by_the_session_close_does_not_end_clean() {
	let (got, err) = round(true).await;
	assert!(
		err.is_some() || got == expected(),
		"the subscription ended Ok(None) with {}/{} frames, got {:?} \
		 (a subscription that did not deliver every group must end with an error, not as complete)",
		got.len(),
		expected().len(),
		got.iter()
			.map(|p| String::from_utf8_lossy(p).into_owned())
			.collect::<Vec<_>>(),
	);
}

/// With the session kept alive the same track arrives whole and ends `Ok(None)`.
#[kio::test]
async fn a_finished_track_ends_clean_while_its_session_lives() {
	let (got, err) = round(false).await;
	assert!(
		err.is_none() && got == expected(),
		"session kept alive: got {} frames, err={err:?}",
		got.len()
	);
}

/// Every wire the session-death rule covers: lite before and after the track and
/// subscribe-response streams, and IETF on its shared and per-request control streams.
const DEATH_VERSIONS: &[&str] = &[
	"moq-lite-03",
	"moq-lite-05",
	"moq-lite-07-wip",
	"moq-transport-18",
	"moq-transport-22",
];

/// The error the publisher's session is aborted with, carried in the close code.
const DEATH: moq_net::SessionError = moq_net::SessionError::App(7);

/// How [`killed`] ends the session.
#[derive(Clone, Copy)]
enum Kill {
	/// The publisher aborts with [`DEATH`].
	Death,
	/// The publisher closes its transport cleanly. Not [`moq_net::Session::close`], whose
	/// drain withdraws the broadcast first, so a fetch would lose its route instead.
	RemoteClose,
	/// The subscriber closes cleanly.
	LocalClose,
}

/// End the session with a group still open, and return the errors the subscriber's
/// `recv_group` and that group end with once it drains what arrived.
async fn killed(version: &str, kill: Kill) -> (Option<moq_net::Error>, Option<moq_net::Error>) {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();

	let subscriber = produce_origin(2);
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(subscriber.clone());
	let MockPair { client, server, .. } = connect_mock(options).await;

	let consumer = subscriber.consume();
	let remote = consumer
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.expect("broadcast resolves")
		.unwrap();
	// Subscribing resolves only once the publisher serves the track, which it does
	// only after seeing the subscription, so the reader runs concurrently.
	let reader = kio::clock::sim::spawn(async move {
		let subscription = moq_net::track::Subscription::default().with_ranges([support::keys(0..)]);
		let mut sub = remote
			.track("video")
			.unwrap()
			.subscribe(subscription)
			.await
			.expect("subscribe");
		let mut group_end = None;
		loop {
			let mut group = match sub.recv_group().await {
				Ok(Some(group)) => group,
				Ok(None) => return (None, group_end),
				Err(err) => return (Some(err), group_end),
			};
			loop {
				match group.read_frame().await {
					Ok(Some(_)) => {}
					Ok(None) => break,
					Err(err) => {
						group_end = Some(err);
						break;
					}
				}
			}
		}
	});

	crate::support::wanted(track.demand())
		.await
		.expect("no subscriber appeared");
	let mut group = track.append_next().unwrap();
	group.write_frame(group.at_start(), HEAD[0]).unwrap();
	settle().await;

	match kill {
		Kill::Death => server.abort(moq_net::Error::Session(DEATH)),
		Kill::RemoteClose => server.abort(moq_net::Error::Cancel),
		Kill::LocalClose => client.clone().close().await.expect("local close"),
	}
	let err = reader.await.expect("reader panicked");
	drop((client, server, group, track, broadcast, publisher, subscriber));
	err
}

/// A session dying mid-track ends the subscriber's track with the session's own
/// error: not a clean end, and not a generic `Dropped` or `Cancel`.
#[kio::test]
async fn a_session_death_ends_the_track_with_its_error() {
	for version in DEATH_VERSIONS {
		let (err, group_end) = kio::clock::timeout(TIMEOUT, killed(version, Kill::Death))
			.await
			.unwrap_or_else(|_| panic!("{version}: the track never ended"));
		assert!(
			matches!(&err, Some(moq_net::Error::Session(code)) if *code == DEATH),
			"{version}: the track ended with {err:?}, not the session's error"
		);
		assert!(
			matches!(&group_end, Some(moq_net::Error::Session(code)) if *code == DEATH),
			"{version}: group ended with {group_end:?}"
		);
	}
}

/// A clean close cuts off the track and its open group with a cancelled session, and a
/// local close reads exactly as the remote one does.
#[kio::test]
async fn a_session_close_cancels_the_track_from_either_side() {
	for version in DEATH_VERSIONS {
		for kill in [Kill::RemoteClose, Kill::LocalClose] {
			let (err, group_end) = kio::clock::timeout(TIMEOUT, killed(version, kill))
				.await
				.unwrap_or_else(|_| panic!("{version}: the track never ended"));
			let cancelled = |err: &Option<moq_net::Error>| {
				matches!(err, Some(moq_net::Error::Session(moq_net::SessionError::Cancel)))
			};
			assert!(cancelled(&err), "{version}: the track ended with {err:?}");
			assert!(cancelled(&group_end), "{version}: the group ended with {group_end:?}");
		}
	}
}

/// End the session while a FETCH waits on a publisher that never answers it, and return
/// the error the fetch ends with.
async fn fetch_killed(version: &str, kill: Kill) -> moq_net::Error {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();

	let subscriber = produce_origin(2);
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(subscriber.clone());
	let MockPair { client, server, .. } = connect_mock(options).await;

	let remote = subscriber
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.expect("broadcast resolves")
		.unwrap();
	let mut fetching = kio::clock::sim::spawn(async move { remote.track("video").unwrap().fetch_group(0, None).await });

	let request = dynamic.requested_track().await.expect("the track request arrives");
	let groups = request.requests();
	let mut track = request.accept(timed());
	// Lite-07 asks for a group not produced yet with a bounded SUBSCRIBE, which waits for it.
	let fill = match version {
		"moq-lite-07-wip" => {
			while track.subscription().is_none() {
				track.subscription_changed().await.expect("the fetch arrives");
			}
			None
		}
		_ => Some(groups.requested_fill().await.expect("the fetch arrives")),
	};

	match kill {
		Kill::Death => server.abort(moq_net::Error::Session(DEATH)),
		Kill::RemoteClose => server.abort(moq_net::Error::Cancel),
		Kill::LocalClose => client.clone().close().await.expect("local close"),
	}
	let err = (&mut fetching)
		.await
		.expect("fetch panicked")
		.err()
		.expect("the unanswered fetch succeeded");
	drop((client, server, fill, track, groups, broadcast, publisher, subscriber));
	err
}

/// A FETCH cut off by a clean close ends as a cancelled session, whichever side closed.
#[kio::test]
async fn a_session_close_cancels_a_pending_fetch_from_either_side() {
	for version in ["moq-lite-05", "moq-lite-07-wip"] {
		for kill in [Kill::RemoteClose, Kill::LocalClose] {
			let err = kio::clock::timeout(TIMEOUT, fetch_killed(version, kill))
				.await
				.unwrap_or_else(|_| panic!("{version}: the fetch never ended"));
			assert!(
				matches!(err, moq_net::Error::Session(moq_net::SessionError::Cancel)),
				"{version}: the fetch ended with {err:?}"
			);
		}
	}
}
