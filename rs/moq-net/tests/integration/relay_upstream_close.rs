#![cfg(feature = "async")]

//! Finished tracks keep reaching a relay's existing subscribers after the publisher's
//! session to the relay ends, cleanly or not.
//!
//! A broadcast has no finished state: a publisher ends its content with a track FIN and
//! goes offline by closing. So nothing keeps the upstream session up for a downstream
//! subscriber still behind: the relay has to serve the tail from its own copy.
//!
//! Deterministic: simulated time over the mock transport. The relay's group streams to
//! the subscriber are held, with a one-message stream buffer, so the relay still holds
//! most of each track when the upstream session ends. The publisher's FINs are
//! acknowledged on arrival, as QUIC does, so its close can drain before the relay reads
//! them.

use crate::WithMax as _;
use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::track::{Range, Subscription};
use moq_net::{Error, Timestamp, Version};
use support::harness::{MockConnectOptions, connect_mock};

/// A millisecond track with no publisher max age: the frames written here carry timestamps,
/// and superseded groups stay readable.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

const TIMEOUT: Duration = Duration::from_secs(10);
/// Lite03 and Lite04 declare no end, so each hop waits this long for a group still owed.
const MAX_DELAY: Duration = Duration::from_secs(1);
const GROUPS: u64 = 4;
const FRAMES: u64 = 8;
/// Tracks finished together, so several SUBSCRIBE FINs are pending when the session ends.
const TRACKS: usize = 3;

const VERSIONS: &[&str] = &[
	"moq-lite-03",
	"moq-lite-04",
	"moq-lite-05",
	"moq-lite-06",
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-22",
];

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// How the publisher's session to the relay ends.
#[derive(Clone, Copy, Debug)]
enum End {
	/// `Session::close`, which drains the tail first.
	Close,
	/// `Session::abort`, once the relay has the whole track.
	Abort,
}

/// What one subscription read: its `(group, frame)` pairs, then how it ended.
type Outcome = (Vec<(u64, u64)>, Result<(), Error>);

/// Read a subscription to its end.
async fn read(mut sub: moq_net::track::Subscriber) -> Outcome {
	let mut got = Vec::new();
	loop {
		let mut group = match sub.recv_group().await {
			Ok(Some(group)) => group,
			Ok(None) => return (got, Ok(())),
			Err(err) => return (got, Err(err)),
		};
		loop {
			match group.read_frame().await {
				Ok(Some(frame)) => {
					let index: u64 = std::str::from_utf8(&frame.payload).unwrap().parse().unwrap();
					got.push((group.start, index));
				}
				Ok(None) => break,
				Err(err) => return (got, Err(err)),
			}
		}
	}
}

/// Publish finished tracks through a relay, end the publisher's session while the
/// subscriber has read none of them, and return what each subscription then reads.
async fn round(name: &str, end: End) -> Vec<Outcome> {
	let version: Version = name.parse().unwrap();
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let tracks: Vec<_> = (0..TRACKS)
		.map(|index| {
			broadcast
				.broadcast()
				.create_track(format!("track{index}").as_str(), timed())
				.unwrap()
		})
		.collect();
	broadcast.announce().unwrap();

	let relay = produce_origin(2);
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(relay.clone());
	let upstream = connect_mock(options).await;

	let subscriber = produce_origin(3);
	let mut options = MockConnectOptions::new(version);
	options.transport.stream_buffer = 0;
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(subscriber.clone());
	let downstream = connect_mock(options).await;

	let consumer = subscriber.consume();
	let remote = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();

	let mut readers = Vec::new();
	for (index, track) in tracks.iter().enumerate() {
		// Every group still within the max age, as a subscription-wide max delay once asked:
		// a time start would be history, which lite-03 never ends, declaring no end.
		let subscription = Subscription::default().with_ranges([Range::ALL]).with_max(MAX_DELAY);
		let sub = remote.track(&format!("track{index}")).unwrap().subscribe(subscription);
		let sub = kio::clock::timeout(TIMEOUT, sub)
			.await
			.expect("the subscription never became active")
			.expect("subscribe");
		readers.push(kio::clock::sim::spawn(read(sub)));
		kio::clock::timeout(TIMEOUT, support::harness::subscribed(track))
			.await
			.expect("no subscriber appeared");
	}
	// A lite-03/04 SUBSCRIBE names no start, so the publisher joins at the newest group once
	// its origin resolves the track, which can follow the subscription reaching it. Simulated
	// time advances only once every task is idle: each join is placed before any group exists.
	kio::clock::sleep(Duration::from_millis(1)).await;

	upstream.server_transport.ack_fins();
	// The subscriber now reads nothing until the upstream session is gone.
	downstream.server_transport.hold_unis();
	for track in &tracks {
		for key in 0..GROUPS {
			let at = |index: u64| Timestamp::from_millis(key * FRAMES + index).unwrap();
			let mut group = track
				.append_group(Frame::new(at(0), 0.to_string().into_bytes()))
				.unwrap();
			for index in 1..FRAMES {
				group
					.write_frame(Frame::new(at(index), index.to_string().into_bytes()))
					.unwrap();
			}
			group.finish().unwrap();
		}
		let _finished = track.clone().finish().unwrap();
	}

	match end {
		End::Close => kio::clock::timeout(TIMEOUT, upstream.server.clone().close())
			.await
			.expect("close timed out")
			.expect("the close drains"),
		End::Abort => {
			// Simulated time advances only once every task is idle: the relay has read
			// everything the unheld upstream hop carried.
			kio::clock::sleep(Duration::from_millis(100)).await;
			upstream.server.abort(Error::Stream(moq_net::StreamError::Cancel));
		}
	}
	drop((tracks, broadcast, publisher, upstream));
	// The relay sees the session and its broadcast go before the subscriber reads on.
	kio::clock::sleep(Duration::from_millis(100)).await;
	downstream.server_transport.release_unis();

	let mut outcomes = Vec::new();
	for reader in readers {
		let outcome = kio::clock::timeout(TIMEOUT, reader)
			.await
			.unwrap_or_else(|_| panic!("{name} {end:?}: a track never ended"))
			.expect("reader panicked");
		outcomes.push(outcome);
	}
	drop((downstream, relay, subscriber));
	outcomes
}

/// Every frame of every track, then a clean end. On a close the transport acknowledges each
/// track's SUBSCRIBE FIN, which lets the close drain, before the relay has read it, so the
/// relay must still read it from the closed session. Lite03 and Lite04 declare no end, so
/// there the relay is still waiting out its tail grace and the FIN is the track's only end.
#[kio::test]
async fn relay_delivers_finished_tracks_after_upstream_closes() {
	let want: Vec<(u64, u64)> = (0..GROUPS)
		.flat_map(|group| (0..FRAMES).map(move |frame| (group * FRAMES, frame)))
		.collect();
	for version in VERSIONS {
		for end in [End::Close, End::Abort] {
			for (track, (mut got, result)) in round(version, end).await.into_iter().enumerate() {
				// Groups arrive in any order; each one's frames arrive in order.
				got.sort_by_key(|&(group, _)| group);
				assert_eq!(got, want, "{version} {end:?} track{track}: result={result:?}");
				assert!(result.is_ok(), "{version} {end:?} track{track}: ended with {result:?}");
			}
		}
	}
}

/// SUBSCRIBE_END can beat a group stream. Closing with that stream lost, before its
/// header or after its first frame, must leave the relay reader with an error.
#[kio::test]
async fn a_declared_end_does_not_cover_a_lost_group() {
	// Only lite-06 and later report the exclusive end while the group is still in flight.
	for version in ["moq-lite-06", "moq-lite-07"] {
		for opened in [false, true] {
			let publisher = produce_origin(1);
			let relay = produce_origin(2);
			let mut options = MockConnectOptions::new(version.parse().unwrap());
			options.server_publish = Some(publisher.consume());
			options.client_subscribe = Some(relay.clone());
			let upstream = connect_mock(options).await;
			let route = publisher.route("live", Default::default()).unwrap();
			let track = route.broadcast().create_track("video", timed()).unwrap();
			let broadcast = relay
				.consume()
				.follow("live", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let mut reader = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
			if !opened {
				upstream.server_transport.hold_unis();
			}
			let group = track
				.append_group(Frame::new(Timestamp::from_millis(1).unwrap(), vec![1]))
				.unwrap();
			let mut reading = if opened {
				let mut reading = reader.recv_group().await.unwrap().unwrap();
				assert!(reading.read_frame().await.unwrap().is_some());
				Some(reading)
			} else {
				group.finish_at(2).unwrap();
				None
			};
			let _track = track.finish().unwrap();
			assert_eq!(reader.finished().await.unwrap().group, 2);
			if !opened {
				assert_eq!(upstream.server_transport.held_unis(), 1);
				upstream.server_transport.drop_unis();
			}
			upstream.server.abort(Error::Session(moq_net::SessionError::Cancel));
			broadcast.closed().await;
			if let Some(group) = &mut reading {
				assert!(group.read_frame().await.is_err());
			}
			assert!(reader.recv_group().await.is_err(), "{version} opened={opened}");
		}
	}
}
