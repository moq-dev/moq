#![cfg(feature = "async")]

//! `Session::close` delivers what the session queued before closing, within a deadline,
//! while `abort` still closes at once.
//!
//! Deterministic: simulated time over the mock transport.

use crate::support;
use support::AppendNext;

use std::time::Duration;

use moq_net::transport::poll::{SendStream as _, Session as _};
use moq_net::{Error, Version};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

const TIMEOUT: Duration = Duration::from_secs(10);

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// The payloads the server read, then how the track ended.
type Read = (Vec<Vec<u8>>, Result<(), Error>);

/// A client publishing one track to a server that subscribes to it.
struct Setup {
	pair: MockPair,
	track: moq_net::track::Producer,
	reader: kio::clock::sim::JoinHandle<Read>,
	_broadcast: moq_net::origin::Route,
}

async fn setup(version: &str) -> Setup {
	setup_with_gate(version, None).await
}

async fn setup_with_gate(version: &str, gate: Option<kio::Consumer<bool>>) -> Setup {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();

	let subscriber = produce_origin(2);
	let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(subscriber.clone());
	options.server_gate = gate;
	let pair = connect_mock(options).await;

	let consumer = subscriber.consume();
	let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();

	// The publisher only learns of a subscription once the subscriber polls it.
	let (ready, active) = futures::channel::oneshot::channel();
	let reader = kio::clock::sim::spawn(async move {
		let mut sub = remote.track("video").unwrap().subscribe(None).await.expect("subscribe");
		let _ = ready.send(());
		let mut got = Vec::new();
		loop {
			let mut group = match sub.recv_group().await {
				Ok(Some(group)) => group,
				Ok(None) => return (got, Ok(())),
				Err(err) => return (got, Err(err)),
			};
			loop {
				match group.read_frame().await {
					Ok(Some(frame)) => got.push(frame.payload.to_vec()),
					Ok(None) => break,
					Err(err) => return (got, Err(err)),
				}
			}
		}
	});

	kio::clock::timeout(TIMEOUT, support::harness::subscribed(&track))
		.await
		.expect("no subscriber appeared");
	// Both ends hold the subscription, so a close tests only the group tail and not a
	// control response still in flight.
	kio::clock::timeout(TIMEOUT, active)
		.await
		.expect("the subscription never became active")
		.expect("reader alive");

	Setup {
		pair,
		track,
		reader,
		_broadcast: broadcast,
	}
}

/// TRACK_INFO creates demand before any SUBSCRIBE, so demand alone cannot gate a drain test.
#[kio::test]
async fn track_info_interest_precedes_a_subscription() {
	for version in ["moq-lite-05", "moq-lite-06", "moq-lite-07"] {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		let _pair = connect_mock(options).await;
		let consumer = subscriber.consume();
		let remote = consumer
			.follow("bcast", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let copy = remote.track("video").unwrap();
		copy.info().await.expect("TRACK_INFO");
		crate::support::wanted(track.demand())
			.await
			.expect("TRACK_INFO holds demand");
		assert!(track.subscription().is_none(), "{version}: no SUBSCRIBE was requested");
	}
}

/// A finished track's last group and FIN reach the subscriber, even though the
/// close is requested before the session wrote them.
#[kio::test]
async fn close_delivers_a_finished_track() {
	close_delivers_a_finished_track_for("moq-lite-05").await;
}

#[kio::test]
async fn ietf_close_delivers_a_finished_track() {
	close_delivers_a_finished_track_for("moq-transport-22").await;
}

async fn close_delivers_a_finished_track_for(version: &str) {
	let Setup {
		pair, track, reader, ..
	} = setup(version).await;

	let group = track.append_next(b"last".as_slice()).unwrap();
	group.finish().unwrap();
	let _track = track.finish().unwrap();

	let started = kio::clock::now();
	kio::clock::timeout(TIMEOUT, pair.client.close())
		.await
		.expect("close timed out")
		.expect("the close drains");
	assert!(
		(kio::clock::now() - started) < Duration::from_secs(1),
		"drained before the deadline"
	);

	let (got, end) = kio::clock::timeout(TIMEOUT, reader)
		.await
		.expect("reader timed out")
		.unwrap();
	assert_eq!(got, vec![b"last".to_vec()]);
	end.expect("the track finishes");
}

/// A track that never finishes holds the drain until the deadline, then the
/// session closes anyway.
#[kio::test]
async fn close_gives_up_on_a_live_track() {
	close_gives_up_on_a_live_track_for("moq-lite-05").await;
}

#[kio::test]
async fn ietf_close_gives_up_on_a_live_track() {
	close_gives_up_on_a_live_track_for("moq-transport-22").await;
}

async fn close_gives_up_on_a_live_track_for(version: &str) {
	let Setup {
		pair, track: _track, ..
	} = setup(version).await;

	let started = kio::clock::now();
	let res = kio::clock::timeout(TIMEOUT, pair.client.close())
		.await
		.expect("close timed out");
	assert!(matches!(res, Err(Error::Timeout)), "{res:?}");
	assert_eq!((kio::clock::now() - started), Duration::from_secs(1));
}

/// A transport that never confirms this side's close, as one waiting on a peer that is gone
/// to acknowledge it might not, still ends the session after a grace,
/// whether a handle closed it or the protocol did over a peer's violation.
#[kio::test]
async fn an_unconfirmed_close_still_ends_the_session() {
	for by_protocol in [false, true] {
		let pair = connect_mock(MockConnectOptions::new("moq-lite-06".parse().unwrap())).await;
		pair.client_transport.withhold_close_confirmation();
		let started = kio::clock::now();
		// A second SETUP stream, which lite's protocol answers by closing the session. Held
		// open, since dropping it resets it before the client reads it.
		let transport = pair.server_transport.clone();
		let _setup = match by_protocol {
			true => {
				let mut send = transport.open_uni(Default::default()).await.expect("open_uni");
				send.write(&[0x01]).await.expect("write");
				Some(send)
			}
			false => {
				pair.client.abort(Error::Session(moq_net::SessionError::GoawayTimeout));
				None
			}
		};

		let err = kio::clock::timeout(TIMEOUT, pair.client.closed())
			.await
			.unwrap_or_else(|_| panic!("by protocol {by_protocol}: the unconfirmed close never ended the session"));
		assert!(
			kio::clock::now() - started < Duration::from_secs(1),
			"by protocol {by_protocol}: ended after {:?} with {err:?}",
			kio::clock::now() - started
		);
		match by_protocol {
			true => assert!(
				!matches!(
					err,
					Error::Session(moq_net::SessionError::GoawayTimeout)
						| Error::Session(moq_net::SessionError::Cancel)
				),
				"{err:?}"
			),
			false => assert!(
				matches!(err, Error::Session(moq_net::SessionError::GoawayTimeout)),
				"{err:?}"
			),
		}
	}
}

/// An abort from another handle cuts a drain short.
#[kio::test]
async fn abort_cuts_a_drain_short() {
	abort_cuts_a_drain_short_for("moq-lite-05").await;
}

#[kio::test]
async fn ietf_abort_cuts_a_drain_short() {
	abort_cuts_a_drain_short_for("moq-transport-22").await;
}

async fn abort_cuts_a_drain_short_for(version: &str) {
	let Setup {
		pair, track: _track, ..
	} = setup(version).await;

	let other = pair.client.clone();
	let started = kio::clock::now();
	let close = kio::clock::sim::spawn(pair.client.close());
	kio::clock::sleep(Duration::from_millis(100)).await;
	other.abort(Error::Stream(moq_net::StreamError::Cancel));

	let res = kio::clock::timeout(TIMEOUT, close)
		.await
		.expect("close timed out")
		.unwrap();
	assert!(res.is_err() && !matches!(res, Err(Error::Timeout)), "{res:?}");
	assert!(
		(kio::clock::now() - started) < Duration::from_secs(1),
		"{res:?} after {:?}",
		(kio::clock::now() - started)
	);
}

#[kio::test]
async fn close_withdraws_announcements_before_closing_the_transport() {
	for version in [
		"moq-lite-01",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		broadcast.announce().unwrap();
		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.client_publish = Some(publisher.consume());
		options.server_subscribe = Some(subscriber.clone());
		let pair = connect_mock(options).await;
		crate::support::announced(&subscriber.consume(), "bcast").await;
		let before = pair.client_transport.finished_streams();
		pair.client.close().await.unwrap();
		assert!(
			pair.client_transport.finished_streams() > before,
			"{version}: announcement ended by cancellation instead of FIN"
		);
	}
}

#[kio::test]
async fn close_times_out_waiting_for_announcement_acknowledgements() {
	for version in [
		"moq-lite-01",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		broadcast.announce().unwrap();
		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.client_publish = Some(publisher.consume());
		options.server_subscribe = Some(subscriber.clone());
		let pair = connect_mock(options).await;
		crate::support::announced(&subscriber.consume(), "bcast").await;
		pair.client_transport.hold_fin_acknowledgements();
		let started = kio::clock::now();
		assert!(matches!(pair.client.close().await, Err(Error::Timeout)), "{version}");
		assert_eq!(kio::clock::now() - started, Duration::from_secs(1));
	}
}

/// A subscriber that announced nothing has nothing to withdraw, so its close never waits
/// on an acknowledgement, however late the peer sends it.
#[kio::test]
async fn close_without_announcements_waits_on_no_acknowledgement() {
	for version in [
		"moq-lite-01",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
	] {
		let publisher = produce_origin(1);
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		broadcast.announce().unwrap();
		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		let pair = connect_mock(options).await;
		crate::support::announced(&subscriber.consume(), "bcast").await;
		pair.client_transport.hold_fin_acknowledgements();
		let started = kio::clock::now();
		pair.client
			.close()
			.await
			.unwrap_or_else(|err| panic!("{version}: {err}"));
		assert_eq!(kio::clock::now(), started, "{version}");
	}
}

/// The versions whose SUBSCRIBE_END lets a subscriber settle its tail, and FIN, at once.
const SETTLED_TAIL: [&str; 3] = ["moq-lite-05", "moq-lite-06", "moq-lite-07"];

/// A transport ACK is not proof the subscriber read the final group: a receiver may drop
/// unread bytes on close.
#[kio::test]
async fn close_tail() {
	for version in SETTLED_TAIL {
		close_tail_for(version).await;
	}
}

async fn close_tail_for(version: &str) {
	let Setup {
		pair, track, reader, ..
	} = setup(version).await;
	pair.client_transport.ack_fins();
	pair.client_transport.hold_unis();
	let group = track.append_next(b"last".as_slice()).unwrap();
	group.finish().unwrap();
	let _track = track.finish().unwrap();
	let close = kio::clock::sim::spawn(pair.client.close());
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(
		!close.is_finished(),
		"{version}: close must wait for the subscriber, not the transport ACK"
	);
	pair.client_transport.release_unis();
	let res = close.await.unwrap();
	assert!(
		res.is_ok(),
		"{version}: close drains after the subscriber reads the tail: {res:?}"
	);
	let (got, end) = reader.await.unwrap();
	assert_eq!(got, vec![b"last".to_vec()], "{version}");
	assert!(end.is_ok(), "{version}: track ends cleanly: {end:?}");
}

/// A peer that never acknowledges the track end cannot report a successful close.
#[kio::test]
async fn close_requires_subscriber_fin() {
	for version in SETTLED_TAIL {
		close_requires_subscriber_fin_for(version).await;
	}
}

async fn close_requires_subscriber_fin_for(version: &str) {
	let Setup {
		pair,
		track,
		reader: _reader,
		..
	} = setup(version).await;
	pair.client_transport.ack_fins();
	pair.server_transport.withhold_bidi_fins();
	let group = track.append_next(b"last".as_slice()).unwrap();
	group.finish().unwrap();
	let _track = track.finish().unwrap();
	let started = kio::clock::now();
	let res = pair.client.close().await;
	assert!(matches!(res, Err(Error::Timeout)), "{version}: {res:?}");
	assert_eq!(kio::clock::now() - started, Duration::from_secs(1), "{version}");
}

/// Before lite-05 only the subscriber's grace settles its tail, so the close keeps the
/// ACK drain rather than wait out that timer.
#[kio::test]
async fn earlier_lite_peer_close_reads_buffered_tail() {
	for version in ["moq-lite-01", "moq-lite-02", "moq-lite-03", "moq-lite-04"] {
		peer_close_reads_buffered_tail(version).await;
	}
}

#[kio::test]
async fn ietf_peer_close_reads_buffered_tail() {
	for version in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		peer_close_reads_buffered_tail(version).await;
	}
}

async fn peer_close_reads_buffered_tail(version: &str) {
	let Setup {
		pair, track, reader, ..
	} = setup(version).await;
	// Delivery to the transport acknowledges the FIN before the receiving
	// protocol driver has consumed the buffered stream.
	pair.client_transport.ack_fins();
	let group = track.append_next(b"last".as_slice()).unwrap();
	group.finish().unwrap();
	let _track = track.finish().unwrap();
	pair.client.close().await.expect("released draft still drains on ACKs");
	let (got, _) = reader.await.unwrap();
	assert_eq!(got, vec![b"last".to_vec()], "{version}");
}

/// Legacy session/control streams and the accept error race the buffered group.
/// Holding the whole receiver ensures the close is visible on its first poll.
#[kio::test]
async fn peer_close_before_receiver_poll_keeps_buffered_tail() {
	for version in [
		"moq-lite-01",
		"moq-lite-02",
		"moq-lite-05",
		"moq-lite-06",
		"moq-transport-18",
	] {
		let gate = kio::Producer::new(true);
		let Setup {
			pair, track, reader, ..
		} = setup_with_gate(version, Some(gate.consume())).await;
		*gate.write().ok().expect("receiver gate remains open") = false;
		pair.client_transport.ack_fins();
		let group = track.append_next(b"last".as_slice()).unwrap();
		group.finish().unwrap();
		let _track = track.finish().unwrap();
		let res = pair.client.close().await;
		// From lite-05 the close waits for the subscriber's FIN, which the gate holds back.
		match version {
			"moq-lite-05" | "moq-lite-06" => assert!(matches!(res, Err(Error::Timeout)), "{version}: {res:?}"),
			_ => assert!(res.is_ok(), "{version}: FIN delivery needs no receiver poll: {res:?}"),
		}
		*gate.write().ok().expect("receiver gate remains open") = true;
		let (got, _) = reader.await.unwrap();
		assert_eq!(got, vec![b"last".to_vec()], "{version}");
	}
}

/// A locally unsupported feature uses only the negotiated session registry.
#[kio::test]
async fn unsupported_abort_uses_the_negotiated_session_registry() {
	for protocol in [
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let version: Version = protocol.parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;
		pair.client.abort(Error::Stream(moq_net::StreamError::NotSupported));
		let _ = pair.server.closed().await;
		let (code, _) = pair.server_transport.close_reason().expect("transport closed");
		assert_eq!(code, if version.is_lite() { 0x30 } else { 0x1 }, "{protocol}");
	}
}

/// A Lite-only close code arriving on IETF stays unknown instead of gaining Lite semantics.
#[kio::test]
async fn unsupported_close_is_decoded_by_the_negotiated_session_registry() {
	for protocol in [
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let version: Version = protocol.parse().unwrap();
		let pair = connect_mock(MockConnectOptions::new(version)).await;
		moq_net::transport::poll::Session::close(&pair.server_transport, 0x30, "unsupported");
		let error = pair.client.closed().await;
		let expected = if version.is_lite() {
			moq_net::SessionError::Unsupported
		} else {
			moq_net::SessionError::Unknown(0x30)
		};
		assert!(matches!(error, Error::Session(code) if code == expected), "{protocol}");
	}
}

/// moq-lite's own session range (0x30-0x3f) is never sent as an unknown code on either
/// wire, while a code outside it passes through.
#[kio::test]
async fn an_unknown_lite_range_abort_is_unspecified_on_every_wire() {
	for protocol in [
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	] {
		for (unknown, expected) in [(0x31, 0x1), (0x20, 0x20)] {
			let version: Version = protocol.parse().unwrap();
			let pair = connect_mock(MockConnectOptions::new(version)).await;
			pair.client
				.abort(Error::Session(moq_net::SessionError::Unknown(unknown)));
			let _ = pair.server.closed().await;
			let (code, _) = pair.server_transport.close_reason().expect("transport closed");
			assert_eq!(code, expected, "{protocol} {unknown:#x}");
		}
	}
}

/// How the server's session ended, as `closed` reports it and as its stats record it.
async fn ended(version: &str, close: impl FnOnce(&MockPair)) -> (Error, moq_net::stats::Failures) {
	let registry = moq_net::stats::Registry::new(Default::default());
	let mut options = MockConnectOptions::new(version.parse().unwrap());
	options.server_stats = registry
		.tier(Default::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("room")));
	let pair = connect_mock(options).await;
	close(&pair);
	let err = kio::clock::timeout(TIMEOUT, pair.server.closed())
		.await
		.expect("the session closes");
	drop(pair);
	// The drivers release the stats once the transport has closed under them.
	kio::clock::sleep(Duration::from_secs(1)).await;
	let presence = registry.snapshot().sessions()[0].1;
	assert_eq!(presence.sessions_ended, 1, "{version}: the session ended");
	(err, presence.sessions_failed)
}

/// A clean close is `Error::Session(SessionError::Cancel)` and no failure, whichever side closed. Anything else
/// counts by its kind, without the caller recording it.
#[kio::test]
async fn a_session_records_how_it_ended() {
	use moq_net::stats::Failures;
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22", "moq-transport-23"] {
		let (err, failed) = ended(version, |pair| {
			pair.client.abort(Error::Stream(moq_net::StreamError::Cancel))
		})
		.await;
		assert!(
			matches!(err, Error::Session(moq_net::SessionError::Cancel)),
			"{version}: {err:?}"
		);
		assert_eq!(failed, Failures::default(), "{version}");

		// A drain that gave up is still this side ending the session on purpose.
		let (err, failed) = ended(version, |pair| pair.server.abort(Error::GoingAway)).await;
		assert!(
			matches!(err, Error::Session(moq_net::SessionError::Cancel)),
			"{version}: {err:?}"
		);
		assert_eq!(failed, Failures::default(), "{version}");

		let (_, failed) = ended(version, |pair| {
			pair.client.abort(Error::Stream(moq_net::StreamError::App(7)))
		})
		.await;
		assert_eq!(failed.application, 1, "{version}: {failed:?}");

		let (_, failed) = ended(version, |pair| pair.server.abort(Error::Expired)).await;
		assert_eq!(failed.expired, 1, "{version}: {failed:?}");
	}
}

over_a_link!(
	a_session_records_how_it_ended,
	close_requires_subscriber_fin,
	close_tail,
	close_without_announcements_waits_on_no_acknowledgement,
	track_info_interest_precedes_a_subscription,
);
